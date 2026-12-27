// A sequence's iterator (ADR 0081) on a stream faked here, which records the
// credits granted and sends notifications as the engine does: it subscribes
// when made, reads in order, and leaving it any way (`break`, `return()`,
// `close()`, `Symbol.dispose`) cancels its stream at once.
import { describe, expect, onTestFinished, test } from "vitest";
import type { Stream } from "./client-connection.ts";
import type { ChannelOpenOptions } from "./rpc.ts";
import { Sequence } from "./sequence.ts";

/** Each `$/item` notification's number, read as it comes. */
const numberOf = (method: string, params: unknown): number | undefined =>
  method === "$/item" && typeof params === "number" ? params : undefined;

/** A sequence of numbers on a faked stream, and the engine's side of it. */
function sequenced(
  signal?: AbortSignal,
  makeItem: (item: number) => number | Promise<number> = (item) => item,
) {
  const granted: number[] = [];
  let opened = 0;
  let given: ChannelOpenOptions | undefined;
  const answer = Promise.withResolvers<unknown>();
  const open = (options: ChannelOpenOptions): Stream => {
    opened += 1;
    given = options;
    // As the Channel does, a cancelled call rejects with its signal's reason.
    options.signal?.addEventListener("abort", () => answer.reject(options.signal?.reason));
    return { result: answer.promise, grant: (credits) => granted.push(credits) };
  };
  const sequence = new Sequence<number>({
    open,
    itemOf(method, params) {
      const item = numberOf(method, params);
      return item === undefined ? undefined : makeItem(item);
    },
    credits: 4,
    regrant: 2,
    signal,
  });
  onTestFinished(() => {
    sequence.close();
  });
  return {
    sequence,
    granted,
    opened: (): number => opened,
    /** Sends one notification per item. */
    send(...items: number[]): void {
      for (const item of items) given?.notified?.("$/item", item);
    },
    cancelled: (): boolean => given?.signal?.aborted === true,
    end: (): void => answer.resolve({}),
    fail: (error: unknown): void => answer.reject(error),
  };
}

describe("a sequence's iterator", () => {
  test(
    "subscribes when made and reads its items in order, granting credits as they are read",
    { tags: ["story:11-62"] },
    async () => {
      const stream = sequenced();
      expect(stream.opened()).toBe(1);
      expect(stream.granted).toEqual([4]);

      stream.send(1, 2, 3);
      const read = [
        await stream.sequence.next(),
        await stream.sequence.next(),
        await stream.sequence.next(),
      ].map((result) => result.value);
      expect(stream.granted).toEqual([4, 2]);
      stream.end();

      expect(read).toEqual([1, 2, 3]);
      expect(await stream.sequence.next()).toEqual({ done: true, value: undefined });
      expect(stream.cancelled()).toBe(false);
    },
  );

  test(
    "answers reads made at once in order, one item each, granting credits for every item read",
    { tags: ["story:11-62"] },
    async () => {
      const stream = sequenced();

      const reads = [stream.sequence.next(), stream.sequence.next(), stream.sequence.next()];
      stream.send(1, 2, 3);
      const read = (await Promise.all(reads)).map((result) => result.value);
      const after = stream.sequence.next();
      stream.send(4);

      expect(read).toEqual([1, 2, 3]);
      expect(await after).toEqual({ done: false, value: 4 });
      expect(stream.granted).toEqual([4, 2]);
    },
  );

  test(
    "fails with the error that ended its stream once the items before it are read",
    { tags: ["story:11-62"] },
    async () => {
      const stream = sequenced();
      const lost = new Error("events_lost");

      stream.send(1);
      stream.fail(lost);

      expect(await stream.sequence.next()).toEqual({ done: false, value: 1 });
      await expect(stream.sequence.next()).rejects.toBe(lost);
    },
  );

  test.for([
    [
      "`break`",
      async (sequence: Sequence<number>): Promise<void> => {
        for await (const _ of sequence) break;
      },
    ],
    [
      "`return()`",
      async (sequence: Sequence<number>): Promise<void> => {
        await sequence.next();
        await sequence.return();
      },
    ],
    [
      "`close()`",
      async (sequence: Sequence<number>): Promise<void> => {
        await sequence.next();
        sequence.close();
      },
    ],
    [
      "`Symbol.dispose`",
      async (sequence: Sequence<number>): Promise<void> => {
        using reading = sequence;
        await reading.next();
      },
    ],
  ] as const)(
    "unsubscribes on %s: its stream is cancelled and the items still waiting are never read",
    { tags: ["story:11-62"] },
    async ([, leave]) => {
      const stream = sequenced();
      stream.send(1, 2);

      await leave(stream.sequence);

      expect(stream.cancelled()).toBe(true);
      expect(await stream.sequence.next()).toEqual({ done: true, value: undefined });
    },
  );

  test(
    "closes synchronously, ending a read still waiting for an item",
    { tags: ["story:11-62"] },
    async () => {
      const stream = sequenced();
      const waiting = stream.sequence.next();

      stream.sequence.close();

      expect(stream.cancelled()).toBe(true);
      expect(await waiting).toEqual({ done: true, value: undefined });
    },
  );

  test(
    "fails with its signal's reason once the signal aborts, leaving the items already received unread",
    { tags: ["story:11-62"] },
    async () => {
      const stop = new AbortController();
      const stream = sequenced(stop.signal);
      stream.send(1, 2);

      expect(await stream.sequence.next()).toEqual({ done: false, value: 1 });
      stop.abort(new Error("read enough"));

      await expect(stream.sequence.next()).rejects.toThrow("read enough");
      expect(stream.cancelled()).toBe(true);
    },
  );

  test(
    "reads items made asynchronously in the order they came, and stops at the first that fails",
    { tags: ["story:11-62"] },
    async () => {
      const refused = new Error("record_invalid");
      const first = Promise.withResolvers<number>();
      const stream = sequenced(undefined, (item) => {
        if (item < 0) return Promise.reject(refused);
        return item === 1 ? first.promise : Promise.resolve(item * 10);
      });
      stream.send(1, 2, -1, 3);

      const reading = stream.sequence.next();
      first.resolve(10);

      expect(await reading).toEqual({ done: false, value: 10 });
      expect(await stream.sequence.next()).toEqual({ done: false, value: 20 });
      await expect(stream.sequence.next()).rejects.toBe(refused);

      expect(stream.cancelled()).toBe(true);
      expect(await stream.sequence.next()).toEqual({ done: true, value: undefined });
    },
  );

  test(
    "fails with its signal's reason when the signal aborts while an item is being made",
    { tags: ["story:11-62"] },
    async () => {
      const stop = new AbortController();
      const item = Promise.withResolvers<number>();
      const stream = sequenced(stop.signal, () => item.promise);
      stream.send(1);

      const reading = stream.sequence.next();
      stop.abort(new Error("read enough"));
      item.resolve(10);

      await expect(reading).rejects.toThrow("read enough");
      expect(stream.cancelled()).toBe(true);
    },
  );

  test(
    "ends a read whose item fails after the program closed the sequence",
    { tags: ["story:11-62"] },
    async () => {
      const item = Promise.withResolvers<number>();
      const stream = sequenced(undefined, () => item.promise);
      stream.send(1);

      const reading = stream.sequence.next();
      stream.sequence.close();
      item.reject(new Error("record_invalid"));

      expect(await reading).toEqual({ done: true, value: undefined });
    },
  );

  test(
    "keeps items in order and grants credits at a steady cadence while items stay buffered",
    { tags: ["story:11-62"] },
    async () => {
      const stream = sequenced();
      const total = 150;
      stream.send(1, 2);
      const read: number[] = [];
      for (let i = 1; i <= total; i += 1) {
        if (i + 2 <= total) stream.send(i + 2);
        const result = await stream.sequence.next();
        expect(result.done).toBe(false);
        if (!result.done) read.push(result.value);
      }

      expect(read).toEqual(Array.from({ length: total }, (_, index) => index + 1));
      expect(stream.granted).toEqual([4, ...Array.from({ length: 74 }, () => 2)]);
      stream.end();
      expect(await stream.sequence.next()).toEqual({ done: true, value: undefined });
    },
  );

  test(
    "preserves read order when a follow-up read starts as the first promised item arrives",
    { tags: ["story:11-62"] },
    async () => {
      const first = Promise.withResolvers<number>();
      const stream = sequenced(undefined, (item) => (item === 1 ? first.promise : item * 10));

      stream.send(1, 2, 3);
      const p1 = stream.sequence.next();
      const p2 = stream.sequence.next();
      const p3 = p1.then(() => stream.sequence.next());
      first.resolve(10);

      const results = await Promise.all([p1, p2, p3]);
      expect(results).toEqual([
        { done: false, value: 10 },
        { done: false, value: 20 },
        { done: false, value: 30 },
      ]);
      stream.end();
      expect(await stream.sequence.next()).toEqual({ done: true, value: undefined });
    },
  );

  test(
    "ends queued and later reads after a promised item rejects",
    { tags: ["story:11-62"] },
    async () => {
      const first = Promise.withResolvers<number>();
      const stream = sequenced(undefined, (item) => (item === 1 ? first.promise : item));

      stream.send(1, 2);
      const p1 = stream.sequence.next();
      const p2 = stream.sequence.next();
      const failed = new Error("record_invalid");
      first.reject(failed);

      await expect(p1).rejects.toBe(failed);
      expect(await p2).toEqual({ done: true, value: undefined });
      expect(await stream.sequence.next()).toEqual({ done: true, value: undefined });
    },
  );

  test(
    "does not grant credits when aborted at a regrant boundary before the next read",
    { tags: ["story:11-62"] },
    async () => {
      const stop = new AbortController();
      const stream = sequenced(stop.signal);
      stream.send(1, 2, 3);

      expect(await stream.sequence.next()).toEqual({ done: false, value: 1 });
      expect(await stream.sequence.next()).toEqual({ done: false, value: 2 });
      expect(stream.granted).toEqual([4]);

      stop.abort(new Error("stop"));
      await expect(stream.sequence.next()).rejects.toThrow("stop");
      expect(stream.granted).toEqual([4]);
    },
  );

  test(
    "rejects the next read when renewing credits throws synchronously",
    { tags: ["story:11-62"] },
    async () => {
      let given: ChannelOpenOptions | undefined;
      let calls = 0;
      const sequence = new Sequence<number>({
        open: (options) => {
          given = options;
          const result = new Promise<void>((resolve) => {
            options.signal?.addEventListener("abort", () => resolve());
          });
          return {
            result,
            grant: () => {
              calls += 1;
              if (calls === 2) throw new Error("grant_failed");
            },
          };
        },
        itemOf: numberOf,
        credits: 2,
        regrant: 1,
      });

      given?.notified?.("$/item", 1);
      given?.notified?.("$/item", 2);
      expect(await sequence.next()).toEqual({ done: false, value: 1 });

      const second = sequence.next();
      await expect(second).rejects.toThrow("grant_failed");
      sequence.close();
    },
  );
});

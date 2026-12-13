// The Channel over a transport the test plays the engine's side of: what it
// writes, the replies it reads in any order, and how a call that cannot be
// sent fails alone.
import { getEventListeners } from "node:events";
import { afterEach, beforeEach, describe, expect, onTestFinished, test, vi } from "vitest";
import { isRecord } from "./framing.ts";
import {
  CallCancelledError,
  ClosedError,
  ConnectionLostError,
  ConnectionOverloadedError,
  RunNotFoundError,
} from "./generated/index.ts";
import { playedEngine, type PlayedEngine } from "../tests/helpers/played-engine.ts";
import {
  Channel,
  type ChannelBounds,
  type ChannelOwner,
  type ChannelRelinking,
  type TransportEnd,
} from "./rpc.ts";

const owner: ChannelOwner = {
  operationNames: {},
  ended: () => Promise.resolve(new ClosedError("the transport ended")),
  failure: () => new ClosedError("the engine failed the call"),
};

/** Lets every queued write and read settle. */
async function settled(): Promise<void> {
  await new Promise((resolve) => setImmediate(resolve));
}

/** The error `promise` rejects with. */
async function failure(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  throw new Error("the call succeeded");
}

/** Opens a Channel over `engine` and ends both when the test finishes. */
function openedChannel(engine: PlayedEngine, bounds?: ChannelBounds): Channel {
  const channel = new Channel(engine.transport, owner, bounds);
  onTestFinished(async () => {
    engine.end();
    await channel.ended;
  });
  return channel;
}

describe("a Channel", () => {
  test("fails a call whose params cannot be encoded, and leaves nothing to cancel", async () => {
    const engine = playedEngine();
    const channel = openedChannel(engine);

    const error = await failure(channel.call("run.start", { tags: [1n] }));
    channel.cancelAll(new CallCancelledError("the call's Connection was closed"));
    await settled();

    expect({ error: error instanceof TypeError, written: engine.written }).toEqual({
      error: true,
      written: [],
    });
  });

  test("answers each of 50 calls in flight by its id, whatever order the replies come in", async () => {
    const engine = playedEngine();
    const channel = openedChannel(engine);
    const calls = Array.from({ length: 50 }, (_, index) => channel.call("sample.echo", { index }));
    await settled();

    for (let id = 49; id >= 0; id -= 1) {
      engine.send({ id, result: { echoed: id } });
    }
    const answers = await Promise.all(calls);

    expect(answers).toEqual(Array.from({ length: 50 }, (_, id) => ({ echoed: id })));
  });

  test("fails a call in flight with the error its cancellation gives, and tells the engine", async () => {
    const engine = playedEngine();
    const channel = openedChannel(engine);
    const call = failure(channel.call("run.abort", { run_id: "nightly" }));
    await engine.next();

    channel.cancelAll(new CallCancelledError("the call's Connection was closed"));
    const error = await call;
    await engine.next();

    expect(error).toEqual(expect.objectContaining({ code: "call_cancelled" }));
    expect(engine.written).toEqual([
      { jsonrpc: "2.0", id: 0, method: "run.abort", params: { run_id: "nightly" } },
      { jsonrpc: "2.0", method: "$/cancel", params: { id: 0 } },
    ]);
  });

  test("fails a call in flight with its owner's error once the engine's side ends", async () => {
    const engine = playedEngine();
    const channel = openedChannel(engine);
    const call = failure(channel.call("run.start", {}));
    await settled();

    engine.end();

    expect(await call).toMatchObject({ code: "closed" });
  });

  test(
    "refuses a call past its bound on calls waiting, at once, and answers the earlier ones",
    { tags: ["error:connection_overloaded"] },
    async () => {
      const engine = playedEngine();
      const channel = openedChannel(engine, { maxPendingCalls: 2 });
      const earlier = [channel.call("sample.echo", {}), channel.call("sample.echo", {})];

      const error = await failure(channel.call("sample.echo", {}));
      await settled();
      engine.send({ id: 0, result: "first" });
      engine.send({ id: 1, result: "second" });

      expect(error).toBeInstanceOf(ConnectionOverloadedError);
      expect(error).toMatchObject({
        code: "connection_overloaded",
        details: { bound: "pending_calls", value: 2 },
      });
      expect(await Promise.all(earlier)).toEqual(["first", "second"]);
      expect(engine.written).toHaveLength(2);
    },
  );

  test(
    "refuses a call past its bound on bytes waiting to be written, and takes one again once they are",
    { tags: ["error:connection_overloaded"] },
    async () => {
      const writes: (() => void)[] = [];
      const writable = new WritableStream<Uint8Array>(
        { write: () => new Promise<void>((resolve) => writes.push(resolve)) },
        new CountQueuingStrategy({ highWaterMark: 16 }),
      );
      const transport = { readable: new ReadableStream<Uint8Array>(), writable };
      const channel = new Channel(transport, owner, { maxQueuedWriteBytes: 100 });
      const pending: Promise<unknown>[] = [];
      onTestFinished(async () => {
        while (writes.length > 0) {
          writes.shift()?.();
        }
        channel.abandon();
        await channel.ended;
        await Promise.all(pending);
      });
      const text = "x".repeat(100);

      // One message larger than the bound is taken while nothing waits, or it could never be sent.
      pending.push(channel.call("sample.echo", { text }).catch(() => undefined));
      const error = await failure(channel.call("sample.echo", {}));
      await settled();
      writes.shift()?.();
      await settled();
      pending.push(channel.call("sample.echo", {}).catch(() => undefined));
      await settled();

      expect(error).toMatchObject({
        code: "connection_overloaded",
        details: { bound: "queued_write_bytes", value: 100 },
      });
      expect(writes).toHaveLength(1);
    },
  );

  test.for([0, -1, 1.5, Number.NaN])(
    "refuses a bound of %s, taking neither stream",
    { tags: ["error:setting_invalid"] },
    (bound) => {
      const { transport } = playedEngine();

      expect(() => new Channel(transport, owner, { maxPendingCalls: bound })).toThrow(
        expect.objectContaining({ code: "setting_invalid" }),
      );
      expect(() => new Channel(transport, owner, { maxQueuedWriteBytes: bound })).toThrow(
        expect.objectContaining({ code: "setting_invalid" }),
      );
      expect([transport.readable.locked, transport.writable.locked]).toEqual([false, false]);
    },
  );

  test("stops reading the engine's bytes once one of its lines is no message", async () => {
    const stopped: unknown[] = [];
    const readable = new ReadableStream<Uint8Array>({
      start: (controller) => {
        controller.enqueue(new TextEncoder().encode("no message\n"));
      },
      cancel: (reason) => {
        stopped.push(reason);
      },
    });
    const channel = new Channel({ readable, writable: new WritableStream<Uint8Array>() }, owner);

    await channel.ended;

    expect(stopped).toHaveLength(1);
  });

  test("ends on a line that is no message as such, though a write was rejected too", async () => {
    const readable = new ReadableStream<Uint8Array>({
      start: (controller) => {
        controller.enqueue(new TextEncoder().encode("no message\n"));
      },
    });
    const writable = new WritableStream<Uint8Array>({
      write: () => Promise.reject(new Error("the pipe is broken")),
    });
    const ends: TransportEnd[] = [];
    const channel = new Channel(
      { readable, writable },
      {
        ...owner,
        ended: (end) => {
          ends.push(end);
          return Promise.resolve(new ClosedError("the transport ended"));
        },
      },
    );

    await failure(channel.call("run.start", {}));
    await channel.ended;

    expect(ends).toEqual([{ kind: "invalid", line: "no message" }]);
  });

  test("fails a call in flight with the cause of a write the engine's side rejected, its readable still open", async () => {
    const refused = new Error("the pipe is broken");
    const readable = new ReadableStream<Uint8Array>();
    const writable = new WritableStream<Uint8Array>({
      write: () => Promise.reject(refused),
    });
    const ends: TransportEnd[] = [];
    const channel = new Channel(
      { readable, writable },
      {
        ...owner,
        ended: (end) => {
          ends.push(end);
          return Promise.resolve(new ClosedError("the transport ended"));
        },
      },
    );

    const error = await failure(channel.call("run.start", {}));
    await channel.ended;

    expect({ error, ends }).toEqual({
      error: expect.objectContaining({ code: "closed" }),
      ends: [{ kind: "write_failed", cause: refused }],
    });
  });

  test("rejects with signal.reason, sends $/cancel, and frees listeners and slots when aborted synchronously during write", async () => {
    const reason = new CallCancelledError("aborted during write");
    const aborting = new AbortController();
    const decoder = new TextDecoder();
    const written: unknown[] = [];
    const writable = new WritableStream<Uint8Array>({
      write: (chunk) => {
        const message: unknown = JSON.parse(decoder.decode(chunk).trim());
        written.push(message);
        if (written.length === 1) {
          aborting.abort(reason);
        }
      },
    });
    const transport = { readable: new ReadableStream<Uint8Array>(), writable };
    const channel = new Channel(transport, owner, { maxPendingCalls: 1 });
    const pending: Promise<unknown>[] = [];
    onTestFinished(async () => {
      channel.abandon();
      await channel.ended;
      await Promise.all(pending);
    });
    // Let the WritableStream finish its start() microtask so write() runs synchronously inside open().
    await settled();

    const call = channel.call("run.start", {}, { signal: aborting.signal });
    const outcome = await Promise.race([
      call.then(
        () => "resolved",
        (error: unknown) => error,
      ),
      settled().then(() => "pending"),
    ]);
    await settled();
    const next = channel.call("sample.echo", {}).catch((error: unknown) => error);
    pending.push(next);
    await settled();

    expect(outcome).toBe(reason);
    expect(getEventListeners(aborting.signal, "abort")).toHaveLength(0);
    expect(written).toEqual([
      { jsonrpc: "2.0", id: 0, method: "run.start", params: {} },
      { jsonrpc: "2.0", method: "$/cancel", params: { id: 0 } },
      { jsonrpc: "2.0", id: 1, method: "sample.echo", params: {} },
    ]);
  });

  test("returns a rejected Promise when relinking.resends throws synchronously", async () => {
    const engine = playedEngine();
    const closing = new AbortController();
    const channel = new Channel(engine.transport, owner);
    onTestFinished(async () => {
      closing.abort();
      engine.end();
      await channel.ended;
    });
    const boom = new Error("resends failed");
    channel.relinkWith({
      resends: () => {
        throw boom;
      },
      within: 1_000,
      signal: closing.signal,
      reopen: () => Promise.reject(new Error("unreachable")),
      greet: () => Promise.resolve(),
      gaveUp: (cause) => new ConnectionLostError("reconnect failed", { cause }),
    });

    const caught = await channel.call("run.report", {}).catch((error: unknown) => error);

    expect(caught).toBe(boom);
    expect(engine.written).toEqual([]);
  });
});

describe("a Channel under the engine's cap on calls in flight", () => {
  test("keeps 300 calls at most at the cap in flight, sends the rest in the order they were made, and answers them all", async () => {
    const engine = playedEngine();
    const channel = openedChannel(engine);
    channel.capCallsInFlight(256);
    const calls = Array.from({ length: 300 }, (_, index) => channel.call("sample.echo", { index }));
    await settled();
    const sentAtOnce = engine.written.length;

    let mostInFlight = 0;
    for (let id = 0; id < 300; id += 1) {
      await engine.next();
      mostInFlight = Math.max(mostInFlight, engine.written.length - id);
      engine.send({ id, result: { echoed: id } });
    }
    const answers = await Promise.all(calls);

    expect({ sentAtOnce, mostInFlight }).toEqual({ sentAtOnce: 256, mostInFlight: 256 });
    expect(answers).toEqual(Array.from({ length: 300 }, (_, id) => ({ echoed: id })));
    expect(engine.written).toEqual(
      Array.from({ length: 300 }, (_, id) =>
        expect.objectContaining({ id, params: { index: id } }),
      ),
    );
  });

  test(
    "fails a queued call whose timeout passes with deadline_exceeded, never sending it",
    { tags: ["error:deadline_exceeded"] },
    async () => {
      const engine = playedEngine();
      const channel = openedChannel(engine);
      channel.capCallsInFlight(1);
      const first = channel.call("sample.echo", {});

      const error = await failure(
        channel.call(
          "page.goto",
          { timeout: 1 },
          { deadline: { key: "timeout.navigation", value: 1 } },
        ),
      );
      engine.send({ id: 0, result: "first" });
      await first;
      await settled();

      expect(error).toMatchObject({
        code: "deadline_exceeded",
        retryable: true,
        limit: { key: "timeout.navigation", value: 1, layer: "run", origin: "argument" },
        details: { waited_for: "calls_in_flight" },
      });
      expect(engine.written).toEqual([expect.objectContaining({ id: 0 })]);
    },
  );

  test("sends a call queued for part of its own timeout with what is left of it as its timeout", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    try {
      const engine = playedEngine();
      const channel = openedChannel(engine);
      channel.capCallsInFlight(1);
      const first = channel.call("sample.echo", {});
      const queued = channel.call(
        "page.goto",
        { url: "https://example.test", timeout: 1000 },
        { deadline: { key: "timeout.navigation", value: 1000 } },
      );

      await vi.advanceTimersByTimeAsync(40);
      engine.send({ id: 0, result: "first" });
      await first;
      await settled();
      engine.send({ id: 1, result: "navigated" });
      await queued;
      const sent = engine.written[1];
      const params = isRecord(sent) && isRecord(sent["params"]) ? sent["params"] : {};

      expect(params["url"]).toBe("https://example.test");
      expect(params["timeout"]).toBe(960);
    } finally {
      vi.useRealTimers();
    }
  });

  test(
    "fails a queued call that gives no timeout of its own at its setting's value, as hello's result resolved it",
    { tags: ["error:deadline_exceeded"] },
    async () => {
      const engine = playedEngine();
      const channel = openedChannel(engine);
      channel.capCallsInFlight(1);
      channel.boundByTimeoutSettings([
        { key: "timeout.navigation", value: 5, layer: "user_configuration" },
        { key: "timeout.wait", value: null, layer: "run", origin: "settings" },
      ]);
      const first = channel.call("sample.echo", {});

      const error = await failure(
        channel.call(
          "page.goto",
          {},
          { deadline: { key: "timeout.navigation", value: undefined } },
        ),
      );
      engine.send({ id: 0, result: "first" });
      await first;
      await settled();

      expect(error).toMatchObject({
        code: "deadline_exceeded",
        limit: { key: "timeout.navigation", value: 5, layer: "user_configuration" },
        details: { waited_for: "calls_in_flight" },
      });
      expect(engine.written).toEqual([expect.objectContaining({ id: 0 })]);
    },
  );

  test("keeps a queued call waiting whose setting resolved no timeout", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    try {
      const engine = playedEngine();
      const channel = openedChannel(engine);
      channel.capCallsInFlight(1);
      channel.boundByTimeoutSettings([
        { key: "timeout.wait", value: null, layer: "run", origin: "settings" },
      ]);
      const first = channel.call("sample.echo", {});
      let failed = false;
      const queued = channel.call(
        "page.wait_for_load_state",
        {},
        { deadline: { key: "timeout.wait", value: undefined } },
      );
      queued.catch(() => {
        failed = true;
      });

      await engine.next();
      await vi.advanceTimersByTimeAsync(60_000);
      expect(failed).toBe(false);
      engine.send({ id: 0, result: "first" });
      await first;
      await engine.next();
      engine.send({ id: 1, result: "loaded" });

      await expect(queued).resolves.toBe("loaded");
      expect(engine.written[1]).toMatchObject({ params: {} });
    } finally {
      vi.useRealTimers();
    }
  });

  test("keeps a queued call whose timeout is past the longest timer waiting, rather than failing it at once", async () => {
    const warnings: string[] = [];
    const onWarning = (warning: Error): void => {
      warnings.push(warning.name);
    };
    process.on("warning", onWarning);
    try {
      const engine = playedEngine();
      const channel = openedChannel(engine);
      channel.capCallsInFlight(1);
      const first = channel.call("sample.echo", {});
      const thirtyDays = 30 * 24 * 60 * 60 * 1000;
      let failed = false;
      const queued = channel.call(
        "run.finish",
        {},
        { deadline: { key: "timeout.run", value: thirtyDays } },
      );
      queued.catch(() => {
        failed = true;
      });

      await engine.next();
      await settled();
      const failedWhileQueued = failed;
      engine.send({ id: 0, result: "first" });
      await first;
      await engine.next();
      engine.send({ id: 1, result: "finished" });

      expect(failedWhileQueued).toBe(false);
      await expect(queued).resolves.toBe("finished");
      expect(warnings).not.toContain("TimeoutOverflowWarning");
    } finally {
      process.off("warning", onWarning);
    }
  });

  test("never sends a queued call its signal aborts, and sends the next one in its place", async () => {
    const engine = playedEngine();
    const channel = openedChannel(engine);
    channel.capCallsInFlight(1);
    const first = channel.call("sample.echo", {});
    const aborting = new AbortController();
    const aborted = failure(channel.call("sample.echo", {}, { signal: aborting.signal }));
    const next = channel.call("sample.echo", {});

    await engine.next();
    aborting.abort(new CallCancelledError("the program cancelled the call"));
    const error = await aborted;
    engine.send({ id: 0, result: "first" });
    await first;
    await engine.next();
    engine.send({ id: 2, result: "next" });

    expect(error).toMatchObject({ code: "call_cancelled" });
    expect(await next).toBe("next");
    expect(engine.written).toEqual([
      expect.objectContaining({ id: 0 }),
      expect.objectContaining({ id: 2 }),
    ]);
  });

  test("sends a queued stream's credits right after the call itself, never before", async () => {
    const engine = playedEngine();
    const channel = openedChannel(engine);
    channel.capCallsInFlight(1);
    const first = channel.call("sample.echo", {});
    const { id, result } = channel.open("events.subscribe", {});
    void result.catch(() => undefined);
    channel.notify("$/credit", { id, credits: 8 });
    await engine.next();
    await settled();
    const beforeAPlaceFrees = engine.written.length;

    engine.send({ id: 0, result: "first" });
    await first;
    await engine.next();
    await engine.next();

    expect(beforeAPlaceFrees).toBe(1);
    expect(engine.written.slice(1)).toEqual([
      expect.objectContaining({ id: 1, method: "events.subscribe" }),
      expect.objectContaining({ method: "$/credit", params: { id: 1, credits: 8 } }),
    ]);
  });

  test("holds a sent call's place until the engine answers its $/cancel", async () => {
    const engine = playedEngine();
    const channel = openedChannel(engine);
    channel.capCallsInFlight(1);
    const aborting = new AbortController();
    const cancelled = failure(channel.call("sample.echo", {}, { signal: aborting.signal }));
    await engine.next();
    aborting.abort(new CallCancelledError("the program cancelled the call"));
    await cancelled;
    await engine.next();
    const next = channel.call("sample.echo", {});
    await settled();
    const beforeTheEnginesAnswer = engine.written.length;

    engine.send({
      id: 0,
      error: { code: -32006, message: "cancelled", data: { code: "call_cancelled" } },
    });
    await engine.next();
    engine.send({ id: 1, result: "next" });

    expect(beforeTheEnginesAnswer).toBe(2);
    expect(await next).toBe("next");
    expect(engine.written[2]).toMatchObject({ id: 1 });
  });

  test(
    "counts queued calls against its bound on calls waiting, refusing the next at once",
    { tags: ["error:connection_overloaded"] },
    async () => {
      const engine = playedEngine();
      const channel = openedChannel(engine, { maxPendingCalls: 2 });
      channel.capCallsInFlight(1);
      void channel.call("sample.echo", {}).catch(() => undefined);
      void channel.call("sample.echo", {}).catch(() => undefined);

      const error = await failure(channel.call("sample.echo", {}));
      await settled();

      expect(error).toMatchObject({
        code: "connection_overloaded",
        details: { bound: "pending_calls", value: 2 },
      });
      expect(engine.written).toHaveLength(1);
    },
  );

  test(
    "checks elapsed time at dispatch even when timer callbacks are late, failing expired explicit and default-bounded calls unsent",
    { tags: ["error:deadline_exceeded"] },
    async () => {
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
      try {
        const engine = playedEngine();
        const channel = openedChannel(engine);
        channel.capCallsInFlight(1);
        channel.boundByTimeoutSettings([
          { key: "timeout.navigation", value: 500, layer: "user_configuration" },
        ]);
        const first = channel.call("sample.echo", {});
        const explicitExpired = failure(
          channel.call(
            "page.goto",
            { url: "https://expired-explicit.test", timeout: 1_000 },
            { deadline: { key: "timeout.navigation", value: 1_000 } },
          ),
        );
        const defaultExpired = failure(
          channel.call(
            "page.goto",
            { url: "https://expired-default.test" },
            { deadline: { key: "timeout.navigation", value: undefined } },
          ),
        );
        const stillEligible = channel.call(
          "page.goto",
          { url: "https://eligible.test", timeout: 2_000 },
          { deadline: { key: "timeout.navigation", value: 2_000 } },
        );

        // Move the clock past the first two deadlines without firing timers (late callbacks).
        vi.setSystemTime(Date.now() + 1_000);
        engine.send({ id: 0, result: "first" });
        await first;
        await settled();

        const [explicitErr, defaultErr] = await Promise.all([explicitExpired, defaultExpired]);
        expect(explicitErr).toMatchObject({
          code: "deadline_exceeded",
          limit: { key: "timeout.navigation", value: 1_000, layer: "run", origin: "argument" },
          details: { waited_for: "calls_in_flight" },
        });
        expect(defaultErr).toMatchObject({
          code: "deadline_exceeded",
          limit: { key: "timeout.navigation", value: 500, layer: "user_configuration" },
          details: { waited_for: "calls_in_flight" },
        });

        // Only call 0 and the eligible call 3 were ever sent; expired calls stayed unsent.
        expect(engine.written).toHaveLength(2);
        const sent = engine.written[1];
        const params = isRecord(sent) && isRecord(sent["params"]) ? sent["params"] : {};
        expect(sent).toMatchObject({ id: 3 });
        expect(params["url"]).toBe("https://eligible.test");
        expect(params["timeout"]).toBe(1_000);

        engine.send({ id: 3, result: "navigated" });
        await expect(stillEligible).resolves.toBe("navigated");
      } finally {
        vi.useRealTimers();
      }
    },
  );

  test("rounds a positive sub-millisecond remainder up to 1 ms and preserves invalid explicit timeouts for engine validation", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    try {
      const engine = playedEngine();
      const channel = openedChannel(engine);
      channel.capCallsInFlight(1);
      const first = channel.call("sample.echo", {});
      const nearExpiry = channel.call(
        "page.goto",
        { url: "https://near.test", timeout: 1_000 },
        { deadline: { key: "timeout.navigation", value: 1_000 } },
      );
      const zeroRaw = channel.call(
        "page.goto",
        { url: "https://zero.test", timeout: 0 },
        { deadline: { key: "timeout", value: 0 } },
      );

      vi.setSystemTime(Date.now() + 999.4);
      engine.send({ id: 0, result: "first" });
      await first;
      await settled();

      const sentNear = engine.written[1];
      const nearParams =
        isRecord(sentNear) && isRecord(sentNear["params"]) ? sentNear["params"] : {};
      expect(nearParams["timeout"]).toBe(1);

      engine.send({ id: 1, result: "near" });
      await expect(nearExpiry).resolves.toBe("near");
      await settled();

      const sentZero = engine.written[2];
      const zeroParams =
        isRecord(sentZero) && isRecord(sentZero["params"]) ? sentZero["params"] : {};
      expect(zeroParams["timeout"]).toBe(0);
      engine.send({ id: 2, result: "validated" });
      await expect(zeroRaw).resolves.toBe("validated");
    } finally {
      vi.useRealTimers();
    }
  });

  test("preserves the reduced wire timeout across a permitted resend after queued dispatch and respects the new cap", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    try {
      const [first, second] = [playedEngine(), playedEngine()];
      const closing = new AbortController();
      const channel = new Channel(first.transport, owner);
      channel.capCallsInFlight(1);
      channel.relinkWith({
        resends: (method) => method === "run.report" || method === "page.goto",
        within: 30_000,
        signal: closing.signal,
        reopen: () => Promise.resolve(second.transport),
        greet: async (call) => {
          await call("hello", { protocol_version: "1" });
          channel.capCallsInFlight(1);
        },
        gaveUp: (cause) => new ConnectionLostError("reconnect failed", { cause }),
      });

      const holding = channel.call("run.report", {});
      const queuedRead = channel.call(
        "page.goto",
        { url: "https://example.test", timeout: 1_000 },
        { deadline: { key: "timeout.navigation", value: 1_000 } },
      );
      const queuedSecond = channel.call("run.report", { second: true });

      await vi.advanceTimersByTimeAsync(400);
      first.send({ id: 0, result: "held" });
      await expect(holding).resolves.toBe("held");
      await settled();

      // First wire dispatch after 400 ms wait carries 600 ms.
      const firstSent = first.written[1];
      const firstParams =
        isRecord(firstSent) && isRecord(firstSent["params"]) ? firstSent["params"] : {};
      expect(firstParams["timeout"]).toBe(600);

      // Drop the socket after that write and reopen 250 ms later (t = 650 < 1000).
      first.end();
      await vi.advanceTimersByTimeAsync(250);
      await settled();
      const hello = second.written[0];
      if (!isRecord(hello) || typeof hello["id"] !== "number") {
        throw new Error("expected hello on second link");
      }
      second.send({ id: hello["id"], result: { protocol_version: "1" } });
      await settled();

      // Respects the new cap of 1: only the resent page.goto goes out, still carrying 600 ms.
      expect(second.written).toHaveLength(2);
      const resent = second.written[1];
      const resentParams = isRecord(resent) && isRecord(resent["params"]) ? resent["params"] : {};
      expect(resent).toMatchObject({ id: 1, method: "page.goto" });
      expect(resentParams["timeout"]).toBe(600);

      second.send({ id: 1, result: "resent-ok" });
      await expect(queuedRead).resolves.toBe("resent-ok");
      await settled();

      expect(second.written).toHaveLength(3);
      expect(second.written[2]).toMatchObject({ id: 2, method: "run.report" });
      second.send({ id: 2, result: "second-ok" });
      await expect(queuedSecond).resolves.toBe("second-ok");

      closing.abort();
      second.end();
      await channel.ended;
    } finally {
      vi.useRealTimers();
    }
  });

  test("releases a cancelled in-flight place once on normal completion or engine_panicked", async () => {
    const engine = playedEngine();
    const channel = openedChannel(engine);
    channel.capCallsInFlight(1);

    // Case 1: cancel races with normal answer; next call sends exactly once.
    const abort1 = new AbortController();
    const first = failure(channel.call("sample.echo", { n: 1 }, { signal: abort1.signal }));
    await engine.next();
    const second = channel.call("sample.echo", { n: 2 });
    abort1.abort(new CallCancelledError("cancelled"));
    await first;
    await engine.next(); // $/cancel
    await settled();
    expect(engine.written).toHaveLength(2);

    engine.send({ id: 0, result: "late-normal" });
    await engine.next();
    expect(engine.written.filter((m) => isRecord(m) && m["id"] === 1)).toHaveLength(1);

    // Case 2: cancel races with engine_panicked; next call sends exactly once.
    const abort2 = new AbortController();
    const third = failure(channel.call("sample.echo", { n: 3 }, { signal: abort2.signal }));
    const fourth = channel.call("sample.echo", { n: 4 });
    engine.send({ id: 1, result: "second-ok" });
    await expect(second).resolves.toBe("second-ok");
    await engine.next(); // id 2 dispatched
    abort2.abort(new CallCancelledError("cancelled"));
    await third;
    await engine.next(); // $/cancel for id 2
    await settled();
    expect(engine.written.filter((m) => isRecord(m) && m["id"] === 3)).toHaveLength(0);

    engine.send({
      id: 2,
      error: {
        code: -32000,
        message: "engine panicked",
        data: { code: "engine_panicked", group: "internal", retryable: false },
      },
    });
    await engine.next(); // id 3 dispatched once
    expect(engine.written.filter((m) => isRecord(m) && m["id"] === 3)).toHaveLength(1);
    engine.send({ id: 3, result: "fourth-ok" });
    await expect(fourth).resolves.toBe("fourth-ok");
  });
});

/** A Channel to `engine` whose owner serves `crawl_request.handle` with `served`, and no other method. */
function servingChannel(
  engine: PlayedEngine,
  served: (params: unknown, signal: AbortSignal) => Promise<unknown>,
): Channel {
  const channel = new Channel(engine.transport, {
    ...owner,
    serve: (method, params, signal) =>
      method === "crawl_request.handle" ? served(params, signal) : undefined,
  });
  onTestFinished(async () => {
    engine.end();
    await channel.ended;
  });
  return channel;
}

describe("a Channel serving the engine's requests", () => {
  test("answers a request with what its owner serves, and a method it does not serve as JSON-RPC's unknown method", async () => {
    const engine = playedEngine();
    servingChannel(engine, (params) => Promise.resolve({ handled: params }));

    engine.send({ id: 1, method: "crawl_request.handle", params: { attempt: 1 } });
    expect(await engine.next()).toEqual({
      jsonrpc: "2.0",
      id: 1,
      result: { handled: { attempt: 1 } },
    });
    engine.send({ id: 2, method: "route.handle", params: {} });

    expect(await engine.next()).toEqual({
      jsonrpc: "2.0",
      id: 2,
      error: { code: -32601, message: "this Client serves no `route.handle`" },
    });
  });

  test("answers a request whose serving failed with the error's wire class, code, fix and details", async () => {
    const engine = playedEngine();
    const failures = [
      new RunNotFoundError("no Run has this Run ID", {
        fix: "Start the Run first.",
        details: { run_id: "nightly" },
      }),
      new TypeError("a bug"),
    ];
    servingChannel(engine, () => Promise.reject(failures.shift()));

    engine.send({ id: 1, method: "crawl_request.handle", params: {} });
    await engine.next();
    engine.send({ id: 2, method: "crawl_request.handle", params: {} });
    await engine.next();

    expect(engine.written).toEqual([
      {
        jsonrpc: "2.0",
        id: 1,
        error: {
          code: -32001,
          message: "no Run has this Run ID",
          data: {
            code: "run_not_found",
            retryable: false,
            fix: "Start the Run first.",
            run_id: "nightly",
          },
        },
      },
      {
        jsonrpc: "2.0",
        id: 2,
        error: { code: -32007, message: "a bug", data: { code: "internal", retryable: false } },
      },
    ]);
  });

  test(
    "stops a request the engine cancels, answers it call_cancelled, and sends nothing when its serving ends after",
    { tags: ["error:call_cancelled"] },
    async () => {
      const engine = playedEngine();
      const { promise: received, resolve: onSignal } = Promise.withResolvers<AbortSignal>();
      let finish: ((result: unknown) => void) | undefined;
      servingChannel(
        engine,
        (_params, signal) =>
          new Promise((resolve) => {
            onSignal(signal);
            finish = resolve;
          }),
      );

      engine.send({ id: 0, method: "crawl_request.handle", params: {} });
      const signal = await received;
      engine.send({ method: "$/cancel", params: { id: 0 } });
      await engine.next();
      finish?.({});
      await settled();

      expect({ reason: signal.reason, written: engine.written }).toEqual({
        reason: expect.objectContaining({ code: "call_cancelled", details: { by: "client" } }),
        written: [
          {
            jsonrpc: "2.0",
            id: 0,
            error: {
              code: -32006,
              message: "the engine cancelled its request",
              data: { code: "call_cancelled", retryable: false, by: "client" },
            },
          },
        ],
      });
    },
  );

  test("stops what serves a request once the engine's side ends", async () => {
    const engine = playedEngine();
    const { promise: received, resolve: onSignal } = Promise.withResolvers<AbortSignal>();
    const channel = servingChannel(engine, (_params, signal) => {
      onSignal(signal);
      return new Promise((resolve) => {
        signal.addEventListener("abort", () => resolve(undefined), { once: true });
      });
    });

    engine.send({ id: 0, method: "crawl_request.handle", params: {} });
    const signal = await received;
    engine.end();
    await channel.ended;

    expect(signal.reason).toMatchObject({ code: "closed" });
  });
});

/**
 * A Channel over `first` that reaches the engine again over each of `links`
 * in turn, then over none, greeting each with `hello`.
 */
function relinkingChannel(
  first: PlayedEngine,
  links: PlayedEngine[],
  within: number | null = 30_000,
): { channel: Channel; reopened: () => number; closing: AbortController } {
  let reopened = 0;
  const closing = new AbortController();
  const relinking: ChannelRelinking = {
    // `run.new_page` stands for an Effect, every other operation for a read.
    resends: (method) => method !== "run.new_page",
    within,
    signal: closing.signal,
    reopen: () => {
      reopened += 1;
      const link = links.shift();
      return link === undefined
        ? Promise.reject(new Error("connection refused"))
        : Promise.resolve(link.transport);
    },
    greet: async (call) => {
      await call("hello", { protocol_version: "1" });
    },
    // Not the owner's `closed`, so a test tells which of the two ended the Channel by its code.
    gaveUp: (cause) =>
      new ConnectionLostError("reaching the engine again failed within timeout.connect", {
        cause,
      }),
  };
  const allLinks = [first, ...links];
  const channel = new Channel(first.transport, owner);
  channel.relinkWith(relinking);
  onTestFinished(async () => {
    closing.abort();
    for (const link of allLinks) {
      link.end();
    }
    await channel.ended;
  });
  return { channel, reopened: () => reopened, closing };
}

/** Answers the `hello` the Client sent `engine`. */
function answerHello(engine: PlayedEngine): void {
  const hello = engine.written.find(
    (message): message is { id: number } =>
      typeof message === "object" &&
      message !== null &&
      "method" in message &&
      message.method === "hello",
  );
  if (hello === undefined) {
    throw new Error("the Client sent no hello");
  }
  engine.send({ id: hello.id, result: {} });
}

describe("a Channel that reconnects after its link dropped", () => {
  beforeEach(() => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  test(
    "sends a read in flight again by its id once the new link is greeted, then the calls made meanwhile",
    { tags: ["story:11-6", "story:11-32"] },
    async () => {
      const [first, second] = [playedEngine(), playedEngine()];
      const { channel, reopened } = relinkingChannel(first, [second]);
      const read = channel.call("run.report", { run_id: "nightly" });
      await settled();

      first.end();
      await settled();
      const meanwhile = channel.call("run.list", {});
      await vi.advanceTimersByTimeAsync(249);
      const beforeTheDelay = reopened();
      await vi.advanceTimersByTimeAsync(1);
      await settled();
      const greeting = [...second.written];
      answerHello(second);
      await settled();
      second.send({ id: 0, result: { report: "done" } });
      second.send({ id: 1, result: { runs: [] } });

      expect({
        beforeTheDelay,
        greeting,
        written: second.written,
        answers: await Promise.all([read, meanwhile]),
      }).toEqual({
        beforeTheDelay: 0,
        greeting: [{ jsonrpc: "2.0", id: 2, method: "hello", params: { protocol_version: "1" } }],
        written: [
          { jsonrpc: "2.0", id: 2, method: "hello", params: { protocol_version: "1" } },
          { jsonrpc: "2.0", id: 0, method: "run.report", params: { run_id: "nightly" } },
          { jsonrpc: "2.0", id: 1, method: "run.list", params: {} },
        ],
        answers: [{ report: "done" }, { runs: [] }],
      });
    },
  );

  test(
    "fails an Effect in flight with connection_lost, never sending it again",
    { tags: ["story:11-32"] },
    async () => {
      const [first, second] = [playedEngine(), playedEngine()];
      const { channel } = relinkingChannel(first, [second]);
      const effect = failure(channel.call("run.new_page", { run_id: "nightly" }));
      await settled();

      first.end();
      const error = await effect;
      await vi.advanceTimersByTimeAsync(250);
      answerHello(second);
      await settled();

      expect({
        lost: error instanceof ConnectionLostError,
        error,
        written: second.written,
      }).toEqual({
        lost: true,
        error: expect.objectContaining({
          code: "connection_lost",
          group: "unavailable",
          operation: "run.new_page",
        }),
        written: [{ jsonrpc: "2.0", id: 1, method: "hello", params: { protocol_version: "1" } }],
      });
    },
  );

  test(
    "fails a stream it cannot resume with connection_lost, never sending it again",
    { tags: ["story:11-32"] },
    async () => {
      const [first, second] = [playedEngine(), playedEngine()];
      const { channel } = relinkingChannel(first, [second]);
      const stream = failure(
        channel.open("export.stream", {}, { notified: () => undefined }).result,
      );
      await settled();

      first.end();
      const error = await stream;
      await vi.advanceTimersByTimeAsync(250);
      answerHello(second);
      await settled();

      expect({ error, written: second.written }).toEqual({
        error: expect.objectContaining({ code: "connection_lost", operation: "export.stream" }),
        written: [{ jsonrpc: "2.0", id: 1, method: "hello", params: { protocol_version: "1" } }],
      });
    },
  );

  test(
    "resubscribes a stream from where it was, with the credit it still had",
    { tags: ["story:11-6"] },
    async () => {
      const [first, second] = [playedEngine(), playedEngine()];
      const { channel } = relinkingChannel(first, [second]);
      const events: unknown[] = [];
      const stream = channel.open(
        "events.subscribe",
        {},
        {
          notified: (_method, params) => events.push(params),
          resume: () => ({ params: { after: { engine_instance: "a", position: 2 } }, credits: 14 }),
        },
      );
      void stream.result.catch(() => undefined);
      channel.notify("$/credit", { id: stream.id, credits: 16 });
      await settled();

      first.end();
      await vi.advanceTimersByTimeAsync(250);
      answerHello(second);
      await settled();
      second.send({ method: "$/events", params: { id: 0, events: [{ position: 3 }] } });
      await settled();

      expect({ written: second.written.slice(1), events }).toEqual({
        written: [
          {
            jsonrpc: "2.0",
            id: 0,
            method: "events.subscribe",
            params: { after: { engine_instance: "a", position: 2 } },
          },
          { jsonrpc: "2.0", method: "$/credit", params: { id: 0, credits: 14 } },
        ],
        events: [{ id: 0, events: [{ position: 3 }] }],
      });
    },
  );

  test(
    "gives up with its owner's error once the next attempt would start past timeout.connect",
    { tags: ["story:11-6"] },
    async () => {
      const first = playedEngine();
      const { channel, reopened } = relinkingChannel(first, [], 1_000);
      const read = failure(channel.call("run.report", {}));
      await settled();

      first.end();
      await vi.advanceTimersByTimeAsync(750);
      const error = await read;

      // Attempts start at 250 ms and 750 ms; the next would start at 1,750 ms.
      expect({ reopened: reopened(), error }).toEqual({
        reopened: 2,
        error: expect.objectContaining({
          code: "connection_lost",
          operation: "run.report",
          cause: new Error("connection refused"),
        }),
      });
    },
  );

  test(
    "ends as its owner says once it is closed while it waits to reach the engine again",
    { tags: ["story:11-6"] },
    async () => {
      const first = playedEngine();
      const { channel, reopened, closing } = relinkingChannel(first, [playedEngine()]);
      const read = failure(channel.call("run.report", {}));
      await settled();

      first.end();
      await settled();
      closing.abort();
      await channel.ended;

      expect({ reopened: reopened(), error: await read }).toEqual({
        reopened: 0,
        error: expect.objectContaining({ code: "closed", operation: "run.report" }),
      });
    },
  );

  test(
    "ends as its owner says once the new link sends a line that is no message, reaching for no other link",
    { tags: ["story:11-6"] },
    async () => {
      const [first, second] = [playedEngine(), playedEngine()];
      const { channel, reopened } = relinkingChannel(first, [second, playedEngine()]);
      const read = failure(channel.call("run.report", {}));
      await settled();

      first.end();
      await vi.advanceTimersByTimeAsync(250);
      second.sendLine("no message");
      await settled();
      await vi.advanceTimersByTimeAsync(10_000);
      await channel.ended;

      expect({ reopened: reopened(), error: await read }).toEqual({
        reopened: 1,
        error: expect.objectContaining({ code: "closed", operation: "run.report" }),
      });
    },
  );

  test(
    "fails a call it holds while it reaches the engine again once the call's own timeout passes, never sending it",
    { tags: ["story:11-6", "error:deadline_exceeded"] },
    async () => {
      const first = playedEngine();
      const { channel } = relinkingChannel(first, []);
      const deadline = { key: "timeout", value: 1_000 };
      const inFlight = failure(channel.call("run.report", {}, { deadline }));
      await settled();

      first.end();
      await settled();
      const meanwhile = failure(channel.call("run.list", {}, { deadline }));
      await vi.advanceTimersByTimeAsync(1_000);

      const held = {
        code: "deadline_exceeded",
        limit: { key: "timeout", value: 1_000, layer: "run", origin: "argument" },
        details: expect.objectContaining({ waited_for: "hello" }),
      };
      expect(await Promise.all([inFlight, meanwhile])).toEqual([
        expect.objectContaining({ ...held, operation: "run.report" }),
        expect.objectContaining({ ...held, operation: "run.list" }),
      ]);
    },
  );

  test(
    "detaches its abort listener from the reopen attempt signal once a new link is greeted",
    { tags: ["story:11-6"] },
    async () => {
      const [first, second] = [playedEngine(), playedEngine()];
      const closing = new AbortController();
      let attemptSignal: AbortSignal | undefined;
      const channel = new Channel(first.transport, owner);
      channel.relinkWith({
        resends: () => true,
        within: 30_000,
        signal: closing.signal,
        reopen: (signal) => {
          attemptSignal = signal;
          return Promise.resolve(second.transport);
        },
        greet: async (call) => {
          await call("hello", { protocol_version: "1" });
        },
        gaveUp: (cause) => new ConnectionLostError("reconnect failed", { cause }),
      });

      try {
        first.end();
        await vi.advanceTimersByTimeAsync(250);
        await settled();
        answerHello(second);
        await settled();

        if (attemptSignal === undefined) {
          throw new Error("expected reopen to receive an AbortSignal");
        }
        expect(getEventListeners(attemptSignal, "abort")).toHaveLength(0);
      } finally {
        closing.abort();
        second.end();
        await channel.ended;
      }
    },
  );
});

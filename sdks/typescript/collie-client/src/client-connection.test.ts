// Cold-start Trace context loading (ADR 0132) must not delay `hello` or its
// `timeout.connect` deadline arming before the first `await` of `open()`.
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, onTestFinished, test, vi } from "vitest";
import { playedEngine, type PlayedEngine } from "../tests/helpers/played-engine.ts";
import { ClientConnection } from "./client-connection.ts";
import { isRecord } from "./framing.ts";
import {
  CallCancelledError,
  collieErrorClasses,
  collieOperationClasses,
  collieOperationNames,
} from "./generated/index.ts";
import { resumable } from "./resumed-stream.ts";
import type { Transport } from "./rpc.ts";

/** An in-memory transport whose engine side accepts writes and never answers. */
function silentTransport(): Transport {
  const readable = new ReadableStream<Uint8Array>({
    start() {
      // Intentionally unanswered so `hello` hits `timeout.connect`.
    },
  });
  const writable = new WritableStream<Uint8Array>({
    write() {
      // Drain frames without replying.
    },
  });
  return { readable, writable };
}

/** The error `promise` rejects with. */
async function failure(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  throw new Error("expected promise to reject");
}

describe("ClientConnection.open", () => {
  test("arms timeout.connect for hello before cold trace-context loading settles", async () => {
    vi.resetModules();
    const { ClientConnection: FreshClientConnection } = await import("./client-connection.ts");
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    try {
      const opening = failure(
        FreshClientConnection.open({
          transport: silentTransport(),
          needs: "collie",
          errorClasses: {},
          operationNames: {},
        }),
      );
      await vi.advanceTimersByTimeAsync(30_000);
      const error = await opening;

      expect(error).toMatchObject({
        code: "deadline_exceeded",
        group: "deadline_exceeded",
        limit: { key: "timeout.connect", value: 30_000, layer: "default" },
        details: {
          elapsed: 30_000,
          waited_for: "hello",
        },
      });
    } finally {
      vi.useRealTimers();
    }
  });
});

/** Lets every queued write and read settle. */
async function settled(): Promise<void> {
  await new Promise((resolve) => setImmediate(resolve));
}

/** Extracts `params` as a record from a parsed JSON-RPC message. */
function paramsOf(message: Record<string, unknown>): Record<string, unknown> {
  return isRecord(message["params"]) ? message["params"] : {};
}

/** Answers `hello` on `engine` with optional `max_calls_in_flight` and `timeouts`. */
async function answerGreeting(
  engine: PlayedEngine,
  options: {
    readonly maxCallsInFlight?: number | undefined;
    readonly timeouts?: readonly Readonly<Record<string, unknown>>[] | undefined;
  } = {},
): Promise<void> {
  const hello = await engine.next();
  expect(hello["method"]).toBe("hello");
  engine.send({
    id: hello["id"],
    result: {
      protocol_version: "0.1",
      product: "collie",
      product_version: "0.0.0",
      engine_instance: "0123456789abcdef",
      ...(options.maxCallsInFlight === undefined
        ? {}
        : { max_calls_in_flight: options.maxCallsInFlight }),
      ...(options.timeouts === undefined ? {} : { timeouts: options.timeouts }),
    },
  });
}

describe("ClientConnection reconnect caps and rawCall deadlines", () => {
  beforeEach(() => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  test.for([
    {
      name: "raises the cap from 1 to 4",
      firstCap: 1,
      secondCap: 4,
      expectedSentAfterGreet: 4,
    },
    {
      name: "lowers the cap from 4 to 1",
      firstCap: 4,
      secondCap: 1,
      expectedSentAfterGreet: 1,
    },
    {
      name: "clears a stale cap when the new greeting omits max_calls_in_flight",
      firstCap: 1,
      secondCap: undefined,
      expectedSentAfterGreet: 5,
    },
  ])(
    "applies the new greeting's cap on reconnect when it $name",
    async ({ firstCap, secondCap, expectedSentAfterGreet }) => {
      const [first, second] = [playedEngine(), playedEngine()];
      const links = [second];
      const opening = ClientConnection.open({
        transport: first.transport,
        needs: "collie",
        errorClasses: collieErrorClasses,
        operationNames: collieOperationNames,
        reached: { kind: "remote", home: null, url: "ws://127.0.0.1:7900" },
        reconnect: {
          operationClasses: collieOperationClasses,
          reopen: () => {
            const next = links.shift();
            return next === undefined
              ? Promise.reject(new Error("no link"))
              : Promise.resolve(next.transport);
          },
        },
      });
      await answerGreeting(first, { maxCallsInFlight: firstCap });
      const connection = await opening;
      onTestFinished(async () => {
        first.end();
        second.end();
        await connection.close().catch(() => undefined);
      });

      const calls = Array.from({ length: 5 }, (_, index) =>
        connection.call("run.list", { page: index }),
      );
      await settled();
      // Drop link 1 before answering; all 5 replayable `run.list` calls are held.
      first.end();
      await vi.advanceTimersByTimeAsync(250);
      await answerGreeting(second, { maxCallsInFlight: secondCap });
      await settled();

      const requestsAfterHello = second.written.filter(
        (message) => message["method"] === "run.list",
      );
      expect(requestsAfterHello).toHaveLength(expectedSentAfterGreet);

      // Answer every request on link 2 so all 5 calls finish cleanly.
      let answered = 0;
      while (answered < 5) {
        await settled();
        const pending = second.written
          .filter((message) => message["method"] === "run.list")
          .slice(answered);
        for (const message of pending) {
          second.send({ id: message["id"], result: { runs: [] } });
          answered += 1;
        }
      }
      expect(await Promise.all(calls)).toHaveLength(5);
    },
  );

  test("rawCall honors explicit params.timeout for queue deadline and wire subtraction, and passes invalid/null untouched", async () => {
    const engine = playedEngine();
    const opening = ClientConnection.open({
      transport: engine.transport,
      needs: "collie",
      errorClasses: collieErrorClasses,
      operationNames: collieOperationNames,
    });
    await answerGreeting(engine, { maxCallsInFlight: 1 });
    const connection = await opening;
    onTestFinished(async () => {
      engine.end();
      await connection.close().catch(() => undefined);
    });

    const blocker = connection.call("run.list", {});
    await engine.next();
    const subtracted = connection.call("run.finish", { run_id: "r1", timeout: 1_000 });
    const expired = failure(connection.call("run.finish", { run_id: "r2", timeout: 300 }));
    const zeroTimeout = connection.call("run.finish", { run_id: "r3", timeout: 0 });
    const nullTimeout = connection.call("run.finish", { run_id: "r4", timeout: null });
    const badTimeout = connection.call("run.finish", { run_id: "r5" }, { timeout: -5 });

    await vi.advanceTimersByTimeAsync(400);
    expect(await expired).toMatchObject({
      code: "deadline_exceeded",
      limit: { key: "timeout", value: 300, layer: "run", origin: "argument" },
      details: { waited_for: "calls_in_flight" },
    });

    // Release blocker at 400 ms -> r1 dispatches with timeout: 600.
    engine.send({ id: 1, result: { runs: [] } });
    await blocker;
    const sentR1 = await engine.next();
    engine.send({ id: sentR1["id"], result: { run_id: "r1" } });
    await subtracted;

    // r3 (0), r4 (null), r5 (-5) all dispatch untouched for engine validation.
    const sentR3 = await engine.next();
    engine.send({ id: sentR3["id"], result: { run_id: "r3" } });
    await zeroTimeout;
    const sentR4 = await engine.next();
    engine.send({ id: sentR4["id"], result: { run_id: "r4" } });
    await nullTimeout;
    const sentR5 = await engine.next();
    engine.send({ id: sentR5["id"], result: { run_id: "r5" } });
    await badTimeout;

    expect(paramsOf(sentR1)).toMatchObject({ run_id: "r1", timeout: 600 });
    expect(paramsOf(sentR3)).toMatchObject({ run_id: "r3", timeout: 0 });
    expect(paramsOf(sentR4)).toMatchObject({ run_id: "r4", timeout: null });
    expect(paramsOf(sentR5)).toMatchObject({ run_id: "r5", timeout: -5 });
    expect(
      engine.written.some(
        (message) => isRecord(message["params"]) && message["params"]["run_id"] === "r2",
      ),
    ).toBe(false);
  });

  test.for(["run.start", "recipe.start", "catalog_run.start", "crawl.start"] as const)(
    "rawCall never attaches a queue deadline or mutates timeout for Run-lifetime opener %s",
    async (opener) => {
      const engine = playedEngine();
      const opening = ClientConnection.open({
        transport: engine.transport,
        needs: "collie",
        errorClasses: collieErrorClasses,
        operationNames: collieOperationNames,
      });
      await answerGreeting(engine, {
        maxCallsInFlight: 1,
        timeouts: [{ key: "timeout.run", value: 500, layer: "user_configuration" }],
      });
      const connection = await opening;
      onTestFinished(async () => {
        engine.end();
        await connection.close().catch(() => undefined);
      });

      const blocker = connection.call("run.list", {});
      await engine.next();
      const viaParams = connection.call(opener, { timeout: 5_000 });
      const viaOption = connection.call(opener, {}, { timeout: 5_000 });

      // Wait 600 ms — past `timeout.run` (500 ms) — neither opener may expire or lose Run lifetime.
      await vi.advanceTimersByTimeAsync(600);
      engine.send({ id: 1, result: { runs: [] } });
      await blocker;

      const sentParams = await engine.next();
      engine.send({ id: sentParams["id"], result: { run_id: "r-params" } });
      await viaParams;

      const sentOption = await engine.next();
      engine.send({ id: sentOption["id"], result: { run_id: "r-option" } });
      await viaOption;

      expect(paramsOf(sentParams)["timeout"]).toBe(5_000);
      expect(paramsOf(sentOption)["timeout"]).toBe(5_000);
    },
  );

  test("reopens after one write and preserves 600 ms on replayable resend while failing non-replayable Effects", async () => {
    const firstWrites: Record<string, unknown>[] = [];
    const decoder = new TextDecoder();
    let firstController: ReadableStreamDefaultController<Uint8Array> | undefined;
    const firstTransport: Transport = {
      readable: new ReadableStream<Uint8Array>({
        start(controller) {
          firstController = controller;
        },
      }),
      writable: new WritableStream<Uint8Array>({
        write(chunk) {
          const message: unknown = JSON.parse(decoder.decode(chunk));
          if (!isRecord(message)) {
            return undefined;
          }
          firstWrites.push(message);
          if (message["method"] === "hello") {
            firstController?.enqueue(
              new TextEncoder().encode(
                `${JSON.stringify({
                  jsonrpc: "2.0",
                  id: message["id"],
                  result: {
                    protocol_version: "0.1",
                    product: "collie",
                    product_version: "0.0.0",
                    engine_instance: "0123456789abcdef",
                    max_calls_in_flight: 1,
                  },
                })}\n`,
              ),
            );
          } else if (message["method"] === "run.list" && firstWrites.length === 3) {
            // Reopen after this single queued-then-dispatched write by rejecting the write.
            return Promise.reject(new Error("socket closed after one write"));
          }
          return undefined;
        },
      }),
    };
    const second = playedEngine();
    const links = [second];
    const connection = await ClientConnection.open({
      transport: firstTransport,
      needs: "collie",
      errorClasses: collieErrorClasses,
      operationNames: collieOperationNames,
      reached: { kind: "remote", home: null, url: "ws://127.0.0.1:7900" },
      reconnect: {
        operationClasses: collieOperationClasses,
        reopen: () => {
          const next = links.shift();
          return next === undefined
            ? Promise.reject(new Error("no link"))
            : Promise.resolve(next.transport);
        },
      },
    });
    onTestFinished(async () => {
      second.end();
      await connection.close().catch(() => undefined);
    });

    const blocker = connection.call("run.report", { run_id: "blocker" });
    await settled();
    const replayable = connection.call("run.list", { timeout: 1_000 });
    const nonReplayable = failure(connection.call("run.new_page", { run_id: "nightly" }));

    // Queue for 400 ms, then answer blocker so `run.list` dispatches with 600 ms and triggers socket reopen.
    await vi.advanceTimersByTimeAsync(400);
    firstController?.enqueue(
      new TextEncoder().encode(`${JSON.stringify({ jsonrpc: "2.0", id: 1, result: {} })}\n`),
    );
    await blocker;
    await vi.advanceTimersByTimeAsync(250);
    await answerGreeting(second, { maxCallsInFlight: 2 });
    await settled();

    // `run.new_page` was still queued (never dispatched on link 1), so dispatch it on link 2 and test a second drop while it's in flight.
    const resentList = second.written.find((message) => message["method"] === "run.list");
    expect(resentList).toBeDefined();
    expect(isRecord(resentList?.["params"]) ? resentList["params"]["timeout"] : undefined).toBe(
      600,
    );
    second.send({ id: resentList?.["id"], result: { runs: [] } });
    expect(await replayable).toEqual({ runs: [] });

    // `run.new_page` is now in flight on link 2 -> drop link 2 and verify non-replayable fails with connection_lost without resubmission.
    const third = playedEngine();
    links.push(third);
    second.end();
    const lost = await nonReplayable;
    await vi.advanceTimersByTimeAsync(250);
    await answerGreeting(third, { maxCallsInFlight: 2 });
    await settled();

    expect(lost).toMatchObject({ code: "connection_lost", operation: "run.new_page" });
    expect(third.written.some((message) => message["method"] === "run.new_page")).toBe(false);
    third.end();
  });

  test(
    "openModelStream preserves _meta.acting_for_model and _meta.form across resumable reconnect",
    { tags: ["story:4-15"] },
    async () => {
      const [first, second] = [playedEngine(), playedEngine()];
      const links = [second];
      const opening = ClientConnection.open({
        transport: first.transport,
        needs: "collie",
        errorClasses: collieErrorClasses,
        operationNames: collieOperationNames,
        reached: { kind: "remote", home: null, url: "ws://127.0.0.1:7900" },
        reconnect: {
          operationClasses: { ...collieOperationClasses, "run.records": "read" },
          reopen: () => {
            const next = links.shift();
            return next === undefined
              ? Promise.reject(new Error("no link"))
              : Promise.resolve(next.transport);
          },
        },
      });
      await answerGreeting(first);
      const connection = await opening;
      onTestFinished(async () => {
        first.end();
        second.end();
        await connection.close().catch(() => undefined);
      });

      const received: number[] = [];
      const sending = { run_id: "r-1", dataset: "catalog", fresh: true };
      const stream = resumable<number>(
        (sent) => connection.openModelStream("run.records", sending, sent),
        {
          notified: (method, noteParams) => {
            if (
              method === "$/record" &&
              isRecord(noteParams) &&
              isRecord(noteParams["record"]) &&
              typeof noteParams["record"]["number"] === "number"
            ) {
              received.push(noteParams["record"]["number"]);
            }
          },
        },
        {
          read: (method, noteParams) => {
            if (
              method === "$/record" &&
              isRecord(noteParams) &&
              isRecord(noteParams["record"]) &&
              typeof noteParams["record"]["number"] === "number"
            ) {
              return { count: 1, last: noteParams["record"]["number"] };
            }
            return undefined;
          },
          params: (last) => {
            if (last === undefined) {
              return sending;
            }
            const { fresh: _fresh, ...continuing } = sending;
            return { ...continuing, after: last };
          },
        },
      );
      stream.grant(4);

      const initialRequest = await first.next();
      expect(initialRequest["method"]).toBe("run.records");
      expect(paramsOf(initialRequest)).toMatchObject({
        run_id: "r-1",
        dataset: "catalog",
        fresh: true,
        _meta: { form: "tool", acting_for_model: true },
      });

      // Deliver one record on link 1, then drop the link so Channel invokes `resume()`.
      first.send({
        method: "$/record",
        params: { id: initialRequest["id"], record: { number: 1, value: { title: "a" } } },
      });
      await settled();
      expect(received).toEqual([1]);

      first.end();
      await vi.advanceTimersByTimeAsync(250);
      await answerGreeting(second);
      await settled();

      const resumedRequest = second.written.find((message) => message["method"] === "run.records");
      expect(resumedRequest).toBeDefined();
      expect(paramsOf(resumedRequest ?? {})).toMatchObject({
        run_id: "r-1",
        dataset: "catalog",
        after: 1,
        _meta: { form: "tool", acting_for_model: true },
      });
      expect(paramsOf(resumedRequest ?? {})["fresh"]).toBeUndefined();

      const regranted = second.written.find((message) => message["method"] === "$/credit");
      expect(paramsOf(regranted ?? {})).toMatchObject({
        id: resumedRequest?.["id"],
        credits: 3,
      });

      second.send({ id: resumedRequest?.["id"], result: { done: true } });
      await expect(stream.result).resolves.toEqual({ done: true });
    },
  );
});

describe("Run raw handle abort signal forwarding", () => {
  test("forwards AbortSignal from run.call(run.finish) into Daemon recording settlement", async () => {
    const work = mkdtempSync(join(tmpdir(), "gf-raw-signal-"));
    const engine = playedEngine();
    onTestFinished(() => {
      engine.end();
      rmSync(work, { recursive: true, force: true });
    });

    const opening = ClientConnection.open({
      transport: engine.transport,
      needs: "collie",
      errorClasses: collieErrorClasses,
      operationNames: collieOperationNames,
      reached: { kind: "daemon", home: null, url: null },
    });
    await answerGreeting(engine);
    const connection = await opening;
    onTestFinished(async () => {
      await connection.close().catch(() => undefined);
    });

    const recordPath = join(work, "raw-signal.warc");
    const starting = connection.start({
      recording: { mode: "record", path: recordPath },
    });
    const startReq = await engine.next();
    expect(startReq["method"]).toBe("run.start");
    engine.send({
      id: startReq["id"],
      result: {
        run_id: "run-raw-signal",
        lifecycle: "running",
        needs: "collie",
        started_as: "new",
      },
    });
    const run = await starting;

    const controller = new AbortController();
    const cancelReason = new CallCancelledError("cancelled during raw recording settlement");
    const finishing = failure(run.call("run.finish", {}, { signal: controller.signal }));

    const finishReq = await engine.next();
    expect(finishReq["method"]).toBe("run.finish");
    engine.send({
      id: finishReq["id"],
      result: {
        run_id: "run-raw-signal",
        kind: "collie",
        lifecycle: "finished",
        verdict: "verified",
        completeness: "complete",
        started_at: "2026-10-22T06:00:00Z",
        ended_at: "2026-10-22T06:00:01Z",
        usage: {
          model: {
            calls: 0,
            tokens: 0,
            input_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
            price: null,
          },
          browser_time: 0,
          proxy_bytes: 0,
          requests: 0,
        },
      },
    });

    // Wait for Daemon recording settlement (`recording.save_as`) to begin, then abort the signal.
    const saveReq = await engine.next();
    expect(saveReq["method"]).toBe("recording.save_as");
    controller.abort(cancelReason);

    const err = await finishing;
    expect(err).toBe(cancelReason);
    // Drain the initial $/credit notification if sent before $/cancel.
    let nextMsg = await engine.next();
    if (nextMsg["method"] === "$/credit") {
      nextMsg = await engine.next();
    }
    expect(nextMsg["method"]).toBe("$/cancel");
    expect(paramsOf(nextMsg)["id"]).toBe(saveReq["id"]);
  });

  test("session.control follower receives terminal last: true across run.close()", async () => {
    const engine = playedEngine();
    onTestFinished(() => {
      engine.end();
    });

    const opening = ClientConnection.open({
      transport: engine.transport,
      needs: "collie",
      errorClasses: collieErrorClasses,
      operationNames: collieOperationNames,
      reached: { kind: "daemon", home: null, url: null },
    });
    await answerGreeting(engine);
    const connection = await opening;
    onTestFinished(async () => {
      await connection.close().catch(() => undefined);
    });

    const starting = connection.start();
    const startReq = await engine.next();
    engine.send({
      id: startReq["id"],
      result: {
        run_id: "run-b3-ts",
        lifecycle: "running",
        needs: "collie",
        started_as: "new",
      },
    });
    const run = await starting;

    const openingSession = run.newSession();
    const sessionReq = await engine.next();
    expect(sessionReq["method"]).toBe("run.new_session");
    engine.send({ id: sessionReq["id"], result: { session_id: "s-b3-ts" } });
    const session = await openingSession;

    // Start `session.control()`: first read sends `after: undefined`.
    const control = session.control();
    const firstCtrl = await engine.next();
    expect(firstCtrl["method"]).toBe("session.control");
    expect(paramsOf(firstCtrl)).toEqual({ session_id: "s-b3-ts" });
    engine.send({
      id: firstCtrl["id"],
      result: {
        session_id: "s-b3-ts",
        position: 1,
        acting: "waiting",
        stopping: 0,
        pauses: 0,
        watchers: [],
        last: false,
      },
    });
    const first = await control.next();
    expect(first).toEqual({
      done: false,
      value: {
        sessionId: "s-b3-ts",
        position: 1,
        acting: "waiting",
        stopping: 0,
        pauses: 0,
        watchers: [],
        last: false,
      },
    });

    // Close the Run locally between polls (`run.close()` sends `run.abort` and marks Run closed).
    const closingRun = run.close();
    const stopReq = await engine.next();
    expect(stopReq["method"]).toBe("run.abort");
    engine.send({
      id: stopReq["id"],
      result: {
        run_id: "run-b3-ts",
        kind: "collie",
        lifecycle: "stopped",
        verdict: "verified",
        completeness: "complete",
        started_at: "2026-10-22T06:00:00Z",
        ended_at: "2026-10-22T06:00:01Z",
        usage: {
          model: {
            calls: 0,
            tokens: 0,
            input_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
            price: null,
          },
          browser_time: 0,
          proxy_bytes: 0,
          requests: 0,
        },
      },
    });
    await closingRun;

    // Next poll of the already-open follower must still reach the engine and yield `last: true`.
    const secondPromise = control.next();
    const secondCtrl = await engine.next();
    expect(secondCtrl["method"]).toBe("session.control");
    expect(paramsOf(secondCtrl)).toEqual({ session_id: "s-b3-ts", after: 1 });
    engine.send({
      id: secondCtrl["id"],
      result: {
        session_id: "s-b3-ts",
        position: 2,
        acting: "waiting",
        stopping: 0,
        pauses: 0,
        watchers: [],
        last: true,
      },
    });
    const terminal = await secondPromise;
    expect(terminal.done).toBe(false);
    expect(terminal.value?.last).toBe(true);
    expect(await control.next()).toEqual({ done: true, value: undefined });
  });
});

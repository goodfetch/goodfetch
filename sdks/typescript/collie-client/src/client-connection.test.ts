// Cold-start Trace context loading (ADR 0132) must not delay `hello` or its
// `timeout.connect` deadline arming before the first `await` of `open()`.
import { createHash } from "node:crypto";
import { mkdtempSync, rmSync } from "node:fs";
import { createServer, type Server } from "node:http";
import type { Duplex } from "node:stream";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, onTestFinished, test, vi } from "vitest";
import { playedEngine, type PlayedEngine } from "../tests/helpers/played-engine.ts";
import { ClientConnection } from "./client-connection.ts";
import { isRecord } from "./framing.ts";
import {
  CallCancelledError,
  DeadlineExceededError,
  Page,
  RunMovedError,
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

  test("preserves run_id alongside after on primary relink for session.on('page')", async () => {
    const first = playedEngine();
    const second = playedEngine();
    const links = [second];
    const opening = ClientConnection.open({
      transport: first.transport,
      needs: "collie",
      errorClasses: collieErrorClasses,
      operationNames: collieOperationNames,
      timeout: 500,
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
    await answerGreeting(first);
    const connection = await opening;
    onTestFinished(async () => {
      vi.useRealTimers();
      first.end();
      second.end();
      await connection.close().catch(() => undefined);
    });

    const starting = connection.start();
    const startReq = await first.next();
    first.send({
      id: startReq["id"],
      result: { run_id: "run-relink-1", lifecycle: "running", needs: "collie", started_as: "new" },
    });
    const run = await starting;

    const sessPromise = run.newSession();
    const sessReq = await first.next();
    first.send({ id: sessReq["id"], result: { session_id: "sess-1" } });
    const session = await sessPromise;

    const seenPages: Page[] = [];
    const sub = session.on("page", (page) => {
      seenPages.push(page);
    });

    const subReq = await first.next();
    expect(subReq).toMatchObject({
      method: "events.subscribe",
      params: { run_id: "run-relink-1" },
    });
    // Emit one session.page event on link 1 before link 1 drops.
    first.send({
      method: "$/events",
      params: {
        id: subReq["id"],
        events: [
          {
            position: 4,
            event: "session.page",
            data: { page_id: "p1", session_id: "sess-1", url: "https://example.test" },
          },
        ],
      },
    });
    await settled();
    expect(seenPages).toHaveLength(1);
    expect(seenPages[0]).toBeInstanceOf(Page);

    // Drop link 1 -> relink must preserve run_id alongside after!
    first.end();
    await vi.advanceTimersByTimeAsync(250);
    await answerGreeting(second);
    await settled();

    const resumed = second.written.find((message) => message["method"] === "events.subscribe");
    expect(resumed).toMatchObject({
      method: "events.subscribe",
      params: {
        run_id: "run-relink-1",
        after: { engine_instance: "0123456789abcdef", position: 4 },
      },
    });
    sub.close();
    const stopping = run.close();
    await settled();
    const abortReq = second.written.find((message) => message["method"] === "run.abort");
    if (abortReq !== undefined) {
      second.send({ id: abortReq["id"], result: { run_id: "run-relink-1", lifecycle: "stopped" } });
    }
    await stopping;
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

/** Minimal loopback RFC 6455 JSON-RPC WebSocket peer for testing real redirect handshakes. */
interface WsPeer {
  readonly url: string;
  readonly received: Record<string, unknown>[];
  readonly closedCount: () => number;
  closeAllSockets(): void;
  close(): Promise<void>;
}

function encodeWsTextFrame(text: string): Buffer {
  const payload = Buffer.from(text, "utf8");
  if (payload.length < 126) {
    return Buffer.concat([Buffer.from([0x81, payload.length]), payload]);
  }
  const header = Buffer.alloc(4);
  header[0] = 0x81;
  header[1] = 126;
  header.writeUInt16BE(payload.length, 2);
  return Buffer.concat([header, payload]);
}

function decodeWsFrames(
  buffer: Buffer,
  onText: (text: string) => void,
  onClose: () => void,
): Buffer {
  let offset = 0;
  while (offset + 2 <= buffer.length) {
    const opcode = (buffer[offset] ?? 0) & 0x0f;
    const second = buffer[offset + 1] ?? 0;
    const masked = (second & 0x80) !== 0;
    let len = second & 0x7f;
    let pos = offset + 2;
    if (len === 126) {
      if (pos + 2 > buffer.length) break;
      len = buffer.readUInt16BE(pos);
      pos += 2;
    } else if (len === 127) {
      if (pos + 8 > buffer.length) break;
      len = Number(buffer.readBigUInt64BE(pos));
      pos += 8;
    }
    const maskLen = masked ? 4 : 0;
    if (pos + maskLen + len > buffer.length) break;
    const payload = Buffer.alloc(len);
    if (masked) {
      const mask = buffer.subarray(pos, pos + 4);
      pos += 4;
      for (let i = 0; i < len; i += 1) {
        payload[i] = (buffer[pos + i] ?? 0) ^ (mask[i % 4] ?? 0);
      }
    } else {
      buffer.copy(payload, 0, pos, pos + len);
    }
    offset = pos + len;
    if (opcode === 0x8) {
      onClose();
    } else if (opcode === 0x1) {
      onText(payload.toString("utf8"));
    }
  }
  return Buffer.from(buffer.subarray(offset));
}

async function startWsPeer(
  onMessage: (
    message: Record<string, unknown>,
    send: (reply: Record<string, unknown>) => void,
    socket: Duplex,
  ) => void | Promise<void>,
): Promise<WsPeer> {
  const received: Record<string, unknown>[] = [];
  const sockets = new Set<Duplex>();
  let closed = 0;
  const server: Server = createServer();
  server.on("upgrade", (req, socket) => {
    const key = req.headers["sec-websocket-key"];
    if (typeof key !== "string") {
      socket.destroy();
      return;
    }
    const accept = createHash("sha1")
      .update(`${key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`)
      .digest("base64");
    const proto = req.headers["sec-websocket-protocol"]?.split(",")[0]?.trim() ?? "goodfetch.v0";
    socket.write(
      [
        "HTTP/1.1 101 Switching Protocols",
        "Upgrade: websocket",
        "Connection: Upgrade",
        `Sec-WebSocket-Accept: ${accept}`,
        `Sec-WebSocket-Protocol: ${proto}`,
        "",
        "",
      ].join("\r\n"),
    );
    sockets.add(socket);
    const send = (reply: Record<string, unknown>): void => {
      if (!socket.destroyed) {
        socket.write(encodeWsTextFrame(JSON.stringify({ jsonrpc: "2.0", ...reply })));
      }
    };
    let pending: Buffer = Buffer.alloc(0);
    socket.on("data", (chunk: Buffer) => {
      pending = decodeWsFrames(
        Buffer.concat([pending, chunk]),
        (text) => {
          const parsed: unknown = JSON.parse(text);
          if (isRecord(parsed)) {
            received.push(parsed);
            void onMessage(parsed, send, socket);
          }
        },
        () => {
          socket.end();
        },
      );
    });
    socket.on("close", () => {
      sockets.delete(socket);
      closed += 1;
    });
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  if (address === null || typeof address === "string") {
    throw new Error("expected TCP server address");
  }
  return {
    url: `ws://127.0.0.1:${address.port}`,
    received,
    closedCount: () => closed,
    closeAllSockets: () => {
      for (const s of sockets) {
        s.destroy();
      }
    },
    close: () =>
      new Promise<void>((resolve) => {
        for (const s of sockets) {
          s.destroy();
        }
        server.close(() => resolve());
      }),
  };
}

function runMovedReply(id: unknown, url: string): Record<string, unknown> {
  return {
    id,
    error: {
      code: -32000,
      message: "run moved",
      data: {
        code: "run_moved",
        group: "unavailable",
        retryable: true,
        run_id: "run-1",
        owner: "member-b",
        advertise_url: url,
      },
    },
  };
}

async function nextMethod(engine: PlayedEngine, method: string): Promise<Record<string, unknown>> {
  for (;;) {
    const msg = await engine.next();
    if (msg["method"] === method) {
      return msg;
    }
  }
}

describe("ClientConnection run_moved timeout preservation and StreamRedirect over WebSocket", () => {
  test("preserves reduced firstDispatchedTimeoutMs on run_moved without subtracting handshake time, clamps handshake, and keeps defaults fresh", async () => {
    const targetReceived: Record<string, unknown>[] = [];
    const target = await startWsPeer(async (msg, send) => {
      if (msg["method"] === "hello") {
        // Delay handshake 80 ms to prove handshake duration is NOT subtracted from params["timeout"].
        await new Promise((resolve) => setTimeout(resolve, 80));
        send({
          id: msg["id"],
          result: {
            protocol_version: "0.1",
            product: "collie",
            product_version: "0.0.0",
            engine_instance: "eng-target",
            timeouts: [{ key: "timeout.navigation", value: 9_000, layer: "default" }],
          },
        });
        return;
      }
      targetReceived.push(msg);
      send({ id: msg["id"], result: { run_id: "run-1", ok: true } });
    });
    const slowTarget = await startWsPeer(() => {
      // Never answers hello so clamped handshake timeout fires.
    });
    onTestFinished(async () => {
      await target.close();
      await slowTarget.close();
    });

    const primary = playedEngine();
    const opening = ClientConnection.open({
      transport: primary.transport,
      needs: "collie",
      errorClasses: collieErrorClasses,
      operationNames: collieOperationNames,
      timeout: 5_000,
      reached: { kind: "remote", home: null, url: "ws://127.0.0.1:7900" },
    });
    await answerGreeting(primary, {
      maxCallsInFlight: 1,
      timeouts: [{ key: "timeout.navigation", value: 4_000, layer: "default" }],
    });
    const connection = await opening;
    onTestFinished(async () => {
      primary.end();
      await connection.close().catch(() => undefined);
    });

    // 1) Explicit timeout queued ~150 ms behind max_calls_in_flight: 1 -> reduced on primary, preserved exact on target!
    const blocker = connection.call("run.list", {});
    const blockerReq = await primary.next();
    const movedExplicit = connection.call("run.report", { run_id: "run-1", timeout: 1_000 });
    const movedDefault = connection.call("run.report", { run_id: "run-1" });

    await new Promise((resolve) => setTimeout(resolve, 150));
    primary.send({ id: blockerReq["id"], result: { runs: [] } });
    await blocker;

    const primaryExplicit = await primary.next();
    const primaryReduced = paramsOf(primaryExplicit)["timeout"];
    if (typeof primaryReduced !== "number") {
      throw new TypeError("expected numeric timeout on primary dispatch");
    }
    expect(primaryReduced).toBeGreaterThanOrEqual(500);
    expect(primaryReduced).toBeLessThan(950);
    primary.send(runMovedReply(primaryExplicit["id"], target.url));
    expect(await movedExplicit).toEqual({ run_id: "run-1", ok: true });

    const primaryDefault = await primary.next();
    expect("timeout" in paramsOf(primaryDefault)).toBe(false);
    primary.send(runMovedReply(primaryDefault["id"], target.url));
    expect(await movedDefault).toEqual({ run_id: "run-1", ok: true });

    // Target received exact reduced firstDispatchedTimeoutMs (NOT 1000, NOT minus 80ms handshake!) and NO timeout on default call.
    expect(paramsOf(targetReceived[0] ?? {})["timeout"]).toBe(primaryReduced);
    expect("timeout" in paramsOf(targetReceived[1] ?? {})).toBe(false);

    // 2) Handshake clamped to min(timeout.connect=5000, firstDispatchedTimeoutMs): stall on slowTarget expires fast!
    const blocker2 = connection.call("run.list", {});
    const blocker2Req = await primary.next();
    const clampedCall = failure(connection.call("run.report", { run_id: "run-1", timeout: 220 }));
    await new Promise((resolve) => setTimeout(resolve, 120));
    primary.send({ id: blocker2Req["id"], result: { runs: [] } });
    await blocker2;

    const primaryClamped = await primary.next();
    const clampedReduced = paramsOf(primaryClamped)["timeout"];
    if (typeof clampedReduced !== "number") {
      throw new TypeError("expected numeric timeout on clamped dispatch");
    }
    expect(clampedReduced).toBeLessThan(180);
    primary.send(runMovedReply(primaryClamped["id"], slowTarget.url));

    const handshakeErr = await clampedCall;
    expect(handshakeErr).toBeInstanceOf(DeadlineExceededError);
    expect(handshakeErr).toMatchObject({
      code: "deadline_exceeded",
      limit: { key: "timeout", value: clampedReduced, layer: "run", origin: "argument" },
      details: { waited_for: "hello" },
    });
  });

  test("session.on('page') follows single-hop StreamRedirect with after/events.resync, closes temp WS, and fails closed on 2nd redirect", async () => {
    let targetMode: "deliver" | "second-redirect" = "deliver";
    let targetSubscribeParams: Record<string, unknown> | undefined;
    const target = await startWsPeer((msg, send) => {
      if (msg["method"] === "hello") {
        send({
          id: msg["id"],
          result: {
            protocol_version: "0.1",
            product: "collie",
            product_version: "0.0.0",
            engine_instance: "eng-member-b",
          },
        });
        return;
      }
      if (msg["method"] === "events.subscribe") {
        targetSubscribeParams = paramsOf(msg);
        if (targetMode === "second-redirect") {
          send({
            id: msg["id"],
            result: { redirect: { owner: "member-c", url: "ws://127.0.0.1:19999" } },
          });
          return;
        }
        send({
          method: "$/events",
          params: {
            id: msg["id"],
            events: [
              { position: 1, event: "events.resync", data: {} },
              {
                position: 2,
                event: "session.page",
                data: { page_id: "page-from-b", session_id: "sess-1", url: "https://b.test" },
              },
            ],
          },
        });
      }
    });
    onTestFinished(async () => {
      await target.close();
    });

    const primary = playedEngine();
    const opening = ClientConnection.open({
      transport: primary.transport,
      needs: "collie",
      errorClasses: collieErrorClasses,
      operationNames: collieOperationNames,
      timeout: 5_000,
      reached: { kind: "remote", home: null, url: "ws://127.0.0.1:7900" },
    });
    await answerGreeting(primary);
    const connection = await opening;
    onTestFinished(async () => {
      primary.end();
      await connection.close().catch(() => undefined);
    });

    const starting = connection.start();
    const startReq = await primary.next();
    primary.send({
      id: startReq["id"],
      result: { run_id: "run-sr-1", lifecycle: "running", needs: "collie", started_as: "new" },
    });
    const run = await starting;

    const sessPromise = run.newSession();
    const sessReq = await primary.next();
    primary.send({ id: sessReq["id"], result: { session_id: "sess-1" } });
    const session = await sessPromise;

    const pages: Page[] = [];
    const pageArrived = Promise.withResolvers<void>();
    const sub = session.on("page", (page) => {
      pages.push(page);
      if (pages.length === 2) {
        pageArrived.resolve();
      }
    });

    const primarySub = await primary.next();
    expect(primarySub).toMatchObject({
      method: "events.subscribe",
      params: { run_id: "run-sr-1" },
    });
    // Emit one event on primary, then send StreamRedirect to target.
    primary.send({
      method: "$/events",
      params: {
        id: primarySub["id"],
        events: [
          {
            position: 7,
            event: "session.page",
            data: { page_id: "page-from-a", session_id: "sess-1", url: "https://a.test" },
          },
        ],
      },
    });
    primary.send({
      id: primarySub["id"],
      result: { redirect: { owner: "member-b", url: target.url } },
    });

    await pageArrived.promise;
    expect(pages).toHaveLength(2);
    expect(pages[0]).toBeInstanceOf(Page);
    expect(pages[1]).toBeInstanceOf(Page);
    expect(targetSubscribeParams).toEqual({
      run_id: "run-sr-1",
      after: { engine_instance: "0123456789abcdef", position: 7 },
    });

    // Closing the last listener closes the temporary redirected WebSocket.
    sub.close();
    await new Promise((resolve) => setTimeout(resolve, 40));
    expect(target.closedCount()).toBeGreaterThanOrEqual(1);

    // Second consecutive StreamRedirect fails explicit events.subscribe stream with RunMovedError.
    targetMode = "second-redirect";
    const explicit = connection.stream("events.subscribe", { run_id: "run-sr-1" }, {});
    const primarySub2 = await nextMethod(primary, "events.subscribe");
    primary.send({
      id: primarySub2["id"],
      result: { redirect: { owner: "member-b", url: target.url } },
    });
    const loopErr = await failure(explicit.result);
    expect(loopErr).toBeInstanceOf(RunMovedError);

    // Finish run cleanly before close.
    const finishing = run.finish();
    const finishReq = await nextMethod(primary, "run.finish");
    primary.send({
      id: finishReq["id"],
      result: {
        run_id: "run-sr-1",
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
    await finishing;
  });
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

  test("preserves Client-kept dispatchTimeout remaining wall budget on run_moved and fails closed when expired", async () => {
    const targetReceived: Record<string, unknown>[] = [];
    let targetMode: "slow-call" | "slow-hello" = "slow-call";
    const target = await startWsPeer(async (msg, send) => {
      if (msg["method"] === "hello") {
        if (targetMode === "slow-hello") {
          await new Promise((resolve) => setTimeout(resolve, 160));
        }
        send({
          id: msg["id"],
          result: {
            protocol_version: "0.1",
            product: "collie",
            product_version: "0.0.0",
            engine_instance: "eng-target-dispatch",
          },
        });
        return;
      }
      if (msg["method"] === "run.start") {
        targetReceived.push(msg);
      }
      // Stall longer than the remaining Client-kept dispatchTimeout budget.
    });
    onTestFinished(async () => {
      await target.close();
    });

    const primary = playedEngine();
    const opening = ClientConnection.open({
      transport: primary.transport,
      needs: "collie",
      errorClasses: collieErrorClasses,
      operationNames: collieOperationNames,
      timeout: 5_000,
      reached: { kind: "remote", home: null, url: "ws://127.0.0.1:7900" },
    });
    await answerGreeting(primary);
    const connection = await opening;
    onTestFinished(async () => {
      primary.end();
      await connection.close().catch(() => undefined);
    });

    // 1) Partially elapsed dispatchTimeout (250 ms; 100 ms on primary) carries
    //    remaining ~150 ms across redirect without adding `timeout` to wire params.
    const t0 = Date.now();
    const starting1 = failure(connection.start({ dispatchTimeout: 250 }));
    const req1 = await nextMethod(primary, "run.start");
    await new Promise((resolve) => setTimeout(resolve, 100));
    primary.send(runMovedReply(req1["id"], target.url));
    const err1 = await starting1;
    expect(err1).toBeInstanceOf(DeadlineExceededError);
    expect(Date.now() - t0).toBeLessThan(450);
    expect(targetReceived).toHaveLength(1);
    expect(targetReceived.map((msg) => paramsOf(msg)["timeout"])).toEqual([undefined]);

    // 2) Remaining budget exhausted during redirected `hello` fails closed
    //    without ever dispatching `run.start` to the target.
    targetMode = "slow-hello";
    const starting2 = failure(connection.start({ dispatchTimeout: 200 }));
    const req2 = await nextMethod(primary, "run.start");
    await new Promise((resolve) => setTimeout(resolve, 80));
    primary.send(runMovedReply(req2["id"], target.url));
    const err2 = await starting2;
    expect(err2).toBeInstanceOf(DeadlineExceededError);
    expect(targetReceived).toHaveLength(1);
  });
});

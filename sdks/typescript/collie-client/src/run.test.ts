// Unit tests for Run-Lifecycle-bound automatic Daemon Response recording
// publication (ADR 0102, 2026-12-28 amendment; ADRs 0105 and 0116):
// non-terminal ending failures keep publication armed with zero writes,
// confirmed termination disarms and publishes once (preserving Run error
// precedence + RunWarning + logger.warn on terminal failures), and
// `run.close()` publishes once after terminal `run.progress()` without
// sending `run.abort` while writing nothing on non-terminal `run.abort` failure.
import { createHash } from "node:crypto";
import { existsSync } from "node:fs";
import { mkdir, mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, onTestFinished, test, vi } from "vitest";
import { playedEngine, type PlayedEngine } from "../tests/helpers/played-engine.ts";
import { ClientConnection, type Reached } from "./client-connection.ts";
import {
  DeadlineExceededError,
  GoodfetchError,
  LimitReachedError,
  PathNotWritableError,
  SettingInvalidError,
  collieErrorClasses,
  collieOperationNames,
} from "./generated/index.ts";
import type { Logger } from "./logger.ts";
import { alsoInNamespace } from "./raw-call.ts";

const LOCAL_DAEMON: Reached = { kind: "daemon", home: "/tmp/goodfetch", url: null };
const WARC_BODY = "WARC/1.1\r\nWARC-Type: response\r\n\r\n";
const WARC_B64 = Buffer.from(WARC_BODY).toString("base64");
const WARC_DIGEST = createHash("sha256").update(WARC_BODY).digest("hex");

let folder: string;

beforeEach(async () => {
  folder = await mkdtemp(join(tmpdir(), "run-recording-"));
});

afterEach(async () => {
  await rm(folder, { recursive: true, force: true });
});

/** The error `promise` rejects with. */
async function failure(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  throw new Error("expected promise to reject");
}

function runStarted(runId: string, lifecycle = "running"): Record<string, unknown> {
  return {
    run_id: runId,
    started_as: lifecycle === "running" ? "new" : "ended",
    lifecycle,
    run_epoch: 1,
  };
}

function runReport(runId: string, lifecycle: string): Record<string, unknown> {
  return {
    run_id: runId,
    lifecycle,
    verdict: lifecycle === "failed" ? "needs_review" : "verified",
    completeness: lifecycle === "finished" ? "complete" : "incomplete",
    started_at: "2026-12-28T00:00:00Z",
    ended_at: "2026-12-28T00:00:01Z",
    usage: {},
    warnings: [],
  };
}

async function openDaemon(
  engine: PlayedEngine,
  options: {
    readonly logger?: Logger | undefined;
    readonly maxCallsInFlight?: number | undefined;
    readonly reached?: Reached | undefined;
  } = {},
): Promise<ClientConnection> {
  const opening = ClientConnection.open({
    transport: engine.transport,
    needs: "collie",
    errorClasses: collieErrorClasses,
    operationNames: collieOperationNames,
    reached: options.reached ?? LOCAL_DAEMON,
    logger: options.logger,
  });
  const hello = await engine.next();
  expect(hello["method"]).toBe("hello");
  engine.send({
    jsonrpc: "2.0",
    id: hello["id"],
    result: {
      protocol_version: "0.1",
      product: "collie",
      product_version: "0.1.0",
      engine_instance: "0123456789abcdef",
      ...(options.maxCallsInFlight === undefined
        ? {}
        : { max_calls_in_flight: options.maxCallsInFlight }),
    },
  });
  const connection = await opening;
  onTestFinished(async () => {
    engine.end();
    await connection.close().catch(() => undefined);
  });
  return connection;
}

async function answerRecordingSave(engine: PlayedEngine): Promise<Record<string, unknown>> {
  const saveCall = await engine.next();
  expect(saveCall["method"]).toBe("recording.save_as");
  const initialCredits = await engine.next();
  expect(initialCredits["method"]).toBe("$/credit");
  engine.send({
    jsonrpc: "2.0",
    method: "$/chunk",
    params: { id: saveCall["id"], offset: 0, data: WARC_B64 },
  });
  const regrant = await engine.next();
  expect(regrant["method"]).toBe("$/credit");
  engine.send({
    jsonrpc: "2.0",
    id: saveCall["id"],
    result: { size: WARC_BODY.length, digest: WARC_DIGEST, written: false },
  });
  return saveCall;
}

/** Streams a WARC chunk into a failing target and returns the resulting `recording.report_write_failure` RPC. */
async function answerFailingRecordingSave(
  engine: PlayedEngine,
  runId: string,
): Promise<Record<string, unknown>> {
  const saveCall = await engine.next();
  expect(saveCall["method"]).toBe("recording.save_as");
  await engine.next(); // initial $/credit
  engine.send({
    jsonrpc: "2.0",
    method: "$/chunk",
    params: { id: saveCall["id"], offset: 0, data: WARC_B64 },
  });
  engine.send({
    jsonrpc: "2.0",
    id: saveCall["id"],
    result: { size: WARC_BODY.length, digest: WARC_DIGEST, written: false },
  });
  let warnRpc = await engine.next();
  while (warnRpc["method"] === "$/cancel" || warnRpc["method"] === "$/credit") {
    warnRpc = await engine.next();
  }
  expect(warnRpc["method"]).toBe("recording.report_write_failure");
  engine.send({ jsonrpc: "2.0", id: warnRpc["id"], result: { run_id: runId } });
  return warnRpc;
}

function runProgress(
  runId: string,
  lifecycle: string,
  options: { readonly position: number; readonly last: boolean; readonly writer?: string },
): Record<string, unknown> {
  return {
    run_id: runId,
    lifecycle,
    writer: options.writer ?? (lifecycle === "running" ? "live" : "none"),
    epoch: 1,
    position: options.position,
    at: "2026-12-28T00:00:00Z",
    last: options.last,
    pauses: [],
  };
}

function abortCallsOn(engine: PlayedEngine): Record<string, unknown>[] {
  return engine.written.filter((message) => message["method"] === "run.abort");
}

function saveCallsOn(engine: PlayedEngine): Record<string, unknown>[] {
  return engine.written.filter((message) => message["method"] === "recording.save_as");
}

interface CapturedWarn {
  readonly message: string;
  readonly fields: Readonly<Record<string, unknown>> | undefined;
}

function recordingLogger(options: { readonly throwOnWarn?: boolean } = {}): {
  readonly logger: Logger;
  readonly warns: CapturedWarn[];
} {
  const warns: CapturedWarn[] = [];
  const logger: Logger = {
    debug: () => {},
    info: () => {},
    warn: (message, fields) => {
      warns.push({ message, fields });
      if (options.throwOnWarn === true) {
        throw new Error("logger boom");
      }
    },
    error: () => {},
  };
  return { logger, warns };
}

const NON_TERMINAL_CODES = [
  "deadline_exceeded",
  "call_cancelled",
  "connection_lost",
  "closed",
  "engine_exited",
  "connection_overloaded",
  "too_many_calls",
  "run_in_use",
  "run_busy",
  "run_conflict",
  "run_not_found",
  "run_interrupted",
  "run_state_unavailable",
  "run_moved",
  "token_not_authorized",
  "invalid_params",
  "setting_invalid",
  "setting_not_applicable",
] as const;

const ENDING_OPERATION_NAMES = [
  "run.finish",
  "run.stop",
  "run.abort",
  "run.report",
  "crawl.serve",
] as const;

type EndingOperationName = (typeof ENDING_OPERATION_NAMES)[number];

function callEnding(
  run: Awaited<ReturnType<ClientConnection["start"]>>,
  operation: EndingOperationName,
  signal?: AbortSignal,
): Promise<unknown> {
  switch (operation) {
    case "run.finish":
      return run.finish({ signal });
    case "run.stop":
      return run.stop({ signal });
    case "run.abort":
      return run.abort();
    case "run.report":
      return run.report({ signal });
    case "crawl.serve":
      return run.call("crawl.serve", {}, { signal });
    default: {
      const exhaustive: never = operation;
      return exhaustive;
    }
  }
}

describe("Run automatic Daemon recording publication (ADR 0102)", () => {
  test("wait-only engine deadline_exceeded across ending operations keeps publication armed until real end", async () => {
    const engine = playedEngine();
    const connection = await openDaemon(engine);
    const recordPath = join(folder, "wait-timeout.warc");

    const starting = connection.start({ recording: { mode: "record", path: recordPath } });
    const startCall = await engine.next();
    engine.send({ jsonrpc: "2.0", id: startCall["id"], result: runStarted("run-deadline-engine") });
    const run = await starting;
    alsoInNamespace(run, "crawl");

    const endingCalls: readonly {
      readonly method: string;
      readonly invoke: () => Promise<unknown>;
    }[] = [
      { method: "run.finish", invoke: () => run.finish({ timeout: 500 }) },
      { method: "run.stop", invoke: () => run.stop({ timeout: 500 }) },
      { method: "run.abort", invoke: () => run.abort() },
      { method: "run.report", invoke: () => run.report() },
      { method: "crawl.serve", invoke: () => run.call("crawl.serve", {}) },
    ];

    for (const { method, invoke } of endingCalls) {
      const failing = failure(invoke());
      const call = await engine.next();
      expect(call["method"]).toBe(method);
      engine.send({
        jsonrpc: "2.0",
        id: call["id"],
        error: {
          code: -32005,
          message: "wait timed out while the Run kept running",
          data: { code: "deadline_exceeded", retryable: true },
        },
      });
      const err = await failing;
      expect(err).toBeInstanceOf(DeadlineExceededError);
      expect(saveCallsOn(engine)).toHaveLength(0);
      expect(existsSync(recordPath)).toBe(false);
    }

    // Real Run termination disarms and publishes exactly once.
    const finishing = run.finish();
    const finishCall = await engine.next();
    expect(finishCall["method"]).toBe("run.finish");
    engine.send({
      jsonrpc: "2.0",
      id: finishCall["id"],
      result: runReport("run-deadline-engine", "finished"),
    });
    await answerRecordingSave(engine);
    await finishing;

    expect(saveCallsOn(engine)).toHaveLength(1);
    expect(await readFile(recordPath, "utf8")).toBe(WARC_BODY);

    // Subsequent report and close never publish a second time.
    const reporting = run.report();
    const reportCall = await engine.next();
    engine.send({
      jsonrpc: "2.0",
      id: reportCall["id"],
      result: runReport("run-deadline-engine", "finished"),
    });
    await reporting;
    await run.close();
    expect(saveCallsOn(engine)).toHaveLength(1);
  });

  test("client queue deadline_exceeded keeps publication armed until real end", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    try {
      const engine = playedEngine();
      const connection = await openDaemon(engine, { maxCallsInFlight: 1 });
      const recordPath = join(folder, "queue-timeout.warc");

      const starting = connection.start({ recording: { mode: "record", path: recordPath } });
      const startCall = await engine.next();
      engine.send({ jsonrpc: "2.0", id: startCall["id"], result: runStarted("run-queue-timeout") });
      const run = await starting;

      // Occupy the single in-flight slot so `run.finish({ timeout: 250 })` expires in queue.
      const blocker = connection.call("run.list", {});
      const blockerCall = await engine.next();
      const timedOutFinish = failure(run.finish({ timeout: 250 }));

      await vi.advanceTimersByTimeAsync(300);
      const err = await timedOutFinish;
      expect(err).toBeInstanceOf(DeadlineExceededError);
      expect(saveCallsOn(engine)).toHaveLength(0);
      expect(existsSync(recordPath)).toBe(false);

      // Release the slot and let a real `run.finish()` complete and publish once.
      engine.send({ jsonrpc: "2.0", id: blockerCall["id"], result: { runs: [] } });
      await blocker;

      const finishing = run.finish();
      const finishCall = await engine.next();
      expect(finishCall["method"]).toBe("run.finish");
      engine.send({
        jsonrpc: "2.0",
        id: finishCall["id"],
        result: runReport("run-queue-timeout", "finished"),
      });
      await answerRecordingSave(engine);
      await finishing;

      expect(saveCallsOn(engine)).toHaveLength(1);
      expect(await readFile(recordPath, "utf8")).toBe(WARC_BODY);
    } finally {
      vi.useRealTimers();
    }
  });

  test("all 18 closed non-terminal engine error codes keep publication armed and write nothing until real end", async () => {
    const engine = playedEngine();
    const connection = await openDaemon(engine);
    const recordPath = join(folder, "non-terminal-codes.warc");

    const starting = connection.start({ recording: { mode: "record", path: recordPath } });
    const startCall = await engine.next();
    engine.send({ jsonrpc: "2.0", id: startCall["id"], result: runStarted("run-non-term") });
    const run = await starting;
    alsoInNamespace(run, "crawl");

    for (const [index, code] of NON_TERMINAL_CODES.entries()) {
      const op = ENDING_OPERATION_NAMES[index % ENDING_OPERATION_NAMES.length];
      if (op === undefined) {
        throw new Error("missing ending op");
      }
      const failing = failure(callEnding(run, op));
      const call = await engine.next();
      expect(call["method"]).toBe(op);
      engine.send({
        jsonrpc: "2.0",
        id: call["id"],
        error: {
          code: -32002,
          message: `non-terminal refusal: ${code}`,
          data: { code, retryable: false },
        },
      });
      const err = await failing;
      if (!(err instanceof GoodfetchError)) {
        throw new Error(`expected GoodfetchError for ${code}`);
      }
      expect(err.code).toBe(code);
      expect(saveCallsOn(engine)).toHaveLength(0);
      expect(existsSync(recordPath)).toBe(false);
    }

    // Real end still publishes once.
    const finishing = run.finish();
    const finishCall = await engine.next();
    engine.send({
      jsonrpc: "2.0",
      id: finishCall["id"],
      result: runReport("run-non-term", "finished"),
    });
    await answerRecordingSave(engine);
    await finishing;

    expect(saveCallsOn(engine)).toHaveLength(1);
    expect(await readFile(recordPath, "utf8")).toBe(WARC_BODY);
  });

  test("caller cancellation, local validation errors, and non-ended Ok replies keep publication armed with zero writes", async () => {
    const engine = playedEngine();
    const connection = await openDaemon(engine);
    const recordPath = join(folder, "local-and-cancel.warc");

    const starting = connection.start({ recording: { mode: "record", path: recordPath } });
    const startCall = await engine.next();
    engine.send({ jsonrpc: "2.0", id: startCall["id"], result: runStarted("run-local-cancel") });
    const run = await starting;
    alsoInNamespace(run, "crawl");

    // 1. Local pre-send validation errors (`!isEngineReplyError`).
    const badFinishTimeout = await failure(run.finish({ timeout: 0 }));
    expect(badFinishTimeout).toBeInstanceOf(SettingInvalidError);
    const badStopTimeout = await failure(run.stop({ timeout: -1 }));
    expect(badStopTimeout).toBeInstanceOf(SettingInvalidError);
    const badRawMeta = await failure(run.call("run.finish", { _meta: {} }));
    if (!(badRawMeta instanceof GoodfetchError)) {
      throw new Error("expected GoodfetchError for local _meta refusal");
    }
    expect(badRawMeta.code).toBe("invalid_params");
    expect(saveCallsOn(engine)).toHaveLength(0);
    expect(existsSync(recordPath)).toBe(false);

    // 2. Caller AbortSignal cancellation (default AbortError AND a locally-built GoodfetchError
    //    with a terminal code — proving `!isEngineReplyError` prevents premature publication!).
    const abortDefault = new AbortController();
    const cancelledFinish = failure(run.finish({ signal: abortDefault.signal }));
    const cancelledCall = await engine.next();
    expect(cancelledCall["method"]).toBe("run.finish");
    abortDefault.abort();
    const cancelNote = await engine.next();
    expect(cancelNote["method"]).toBe("$/cancel");
    await cancelledFinish;
    expect(saveCallsOn(engine)).toHaveLength(0);
    expect(existsSync(recordPath)).toBe(false);

    const abortFakeTerminal = new AbortController();
    const cancelledServe = failure(
      run.call("crawl.serve", {}, { signal: abortFakeTerminal.signal }),
    );
    const serveCall = await engine.next();
    expect(serveCall["method"]).toBe("crawl.serve");
    abortFakeTerminal.abort(new LimitReachedError("local caller abort reason"));
    const cancelServeNote = await engine.next();
    expect(cancelServeNote["method"]).toBe("$/cancel");
    const fakeTermErr = await cancelledServe;
    expect(fakeTermErr).toBeInstanceOf(LimitReachedError);
    expect(saveCallsOn(engine)).toHaveLength(0);
    expect(existsSync(recordPath)).toBe(false);

    // 3. An `Ok` reply whose `lifecycle` is still `"running"` writes nothing and keeps armed.
    for (const op of ENDING_OPERATION_NAMES) {
      const calling = callEnding(run, op);
      const call = await engine.next();
      expect(call["method"]).toBe(op);
      engine.send({
        jsonrpc: "2.0",
        id: call["id"],
        result: runReport("run-local-cancel", "running"),
      });
      await calling;
      expect(saveCallsOn(engine)).toHaveLength(0);
      expect(existsSync(recordPath)).toBe(false);
    }

    // 4. Real `crawl.serve` termination (`lifecycle: "finished"`) disarms and publishes once.
    const serving = run.call("crawl.serve", {});
    const finalServeCall = await engine.next();
    expect(finalServeCall["method"]).toBe("crawl.serve");
    engine.send({
      jsonrpc: "2.0",
      id: finalServeCall["id"],
      result: runReport("run-local-cancel", "finished"),
    });
    await answerRecordingSave(engine);
    await serving;

    expect(saveCallsOn(engine)).toHaveLength(1);
    expect(await readFile(recordPath, "utf8")).toBe(WARC_BODY);
  });

  test("transport drop during run.finish writes nothing", async () => {
    const engine = playedEngine();
    const connection = await openDaemon(engine);
    const recordPath = join(folder, "transport-drop.warc");

    const starting = connection.start({ recording: { mode: "record", path: recordPath } });
    const startCall = await engine.next();
    engine.send({ jsonrpc: "2.0", id: startCall["id"], result: runStarted("run-drop") });
    const run = await starting;

    const finishing = failure(run.finish());
    const finishCall = await engine.next();
    expect(finishCall["method"]).toBe("run.finish");
    engine.end();

    const err = await finishing;
    expect(err).toBeInstanceOf(GoodfetchError);
    expect(saveCallsOn(engine)).toHaveLength(0);
    expect(existsSync(recordPath)).toBe(false);
  });

  test.for([
    { code: "run_ended", wireClass: -32002, operation: "run.finish" as const },
    { code: "resources_exhausted", wireClass: -32006, operation: "run.stop" as const },
    { code: "internal", wireClass: -32007, operation: "run.abort" as const },
    { code: "limit_reached", wireClass: -32002, operation: "run.report" as const },
    { code: "resources_exhausted", wireClass: -32006, operation: "crawl.serve" as const },
  ])(
    "terminal engine error $code on $operation disarms and publishes once, preserving Run error",
    async ({ code, wireClass, operation }) => {
      const engine = playedEngine();
      const connection = await openDaemon(engine);
      const recordPath = join(folder, `terminal-${code}-${operation.replace(".", "-")}.warc`);

      const starting = connection.start({ recording: { mode: "record", path: recordPath } });
      const startCall = await engine.next();
      engine.send({
        jsonrpc: "2.0",
        id: startCall["id"],
        result: runStarted(`run-term-${code}`),
      });
      const run = await starting;
      alsoInNamespace(run, "crawl");

      const failing = failure(callEnding(run, operation));
      const call = await engine.next();
      expect(call["method"]).toBe(operation);
      engine.send({
        jsonrpc: "2.0",
        id: call["id"],
        error: {
          code: wireClass,
          message: `terminal run failure: ${code}`,
          data: { code, retryable: false },
        },
      });
      await answerRecordingSave(engine);

      const err = await failing;
      if (!(err instanceof GoodfetchError)) {
        throw new Error(`expected GoodfetchError for ${code}`);
      }
      expect(err.code).toBe(code);
      expect(saveCallsOn(engine)).toHaveLength(1);
      expect(await readFile(recordPath, "utf8")).toBe(WARC_BODY);

      // A follow-up `run.report()` or `run.close()` must NOT publish a second time.
      const reporting = run.report();
      const reportCall = await engine.next();
      engine.send({
        jsonrpc: "2.0",
        id: reportCall["id"],
        result: runReport(`run-term-${code}`, "failed"),
      });
      await reporting;
      await run.close();
      expect(saveCallsOn(engine)).toHaveLength(1);
    },
  );

  test.for(["resources_exhausted", "internal"] as const)(
    "terminal engine error %s preserves Run error precedence, persists RunWarning, and logs logger.warn when recording write also fails",
    async (terminalCode) => {
      const { logger, warns } = recordingLogger();
      const engine = playedEngine();
      const connection = await openDaemon(engine, { logger });
      // Directory at target forces `path_not_writable` (`is_a_directory`).
      const dirTarget = join(folder, `dir-${terminalCode}`);
      await mkdir(dirTarget);

      const starting = connection.start({ recording: { mode: "record", path: dirTarget } });
      const startCall = await engine.next();
      engine.send({
        jsonrpc: "2.0",
        id: startCall["id"],
        result: runStarted(`run-precedence-${terminalCode}`),
      });
      const run = await starting;

      const finishing = failure(run.finish());
      const finishCall = await engine.next();
      expect(finishCall["method"]).toBe("run.finish");
      engine.send({
        jsonrpc: "2.0",
        id: finishCall["id"],
        error: {
          code: terminalCode === "internal" ? -32007 : -32006,
          message: `terminal failure ${terminalCode}`,
          data: { code: terminalCode, retryable: false },
        },
      });

      const warnRpc = await answerFailingRecordingSave(engine, `run-precedence-${terminalCode}`);
      expect(warnRpc["params"]).toMatchObject({
        run_id: `run-precedence-${terminalCode}`,
        code: "path_not_writable",
        path: dirTarget,
        details: { reason: "is_a_directory", path: dirTarget },
      });

      const err = await finishing;
      if (!(err instanceof GoodfetchError)) {
        throw new Error("expected GoodfetchError");
      }
      expect(err.code).toBe(terminalCode);
      expect(warns).toHaveLength(1);
      expect(warns[0]?.fields).toMatchObject({
        runId: `run-precedence-${terminalCode}`,
        code: "path_not_writable",
      });
    },
  );

  test("throwing logger.warn after a recording write failure never masks the Run error", async () => {
    const { logger, warns } = recordingLogger({ throwOnWarn: true });
    const engine = playedEngine();
    const connection = await openDaemon(engine, { logger });
    const dirTarget = join(folder, "dir-throwing-logger");
    await mkdir(dirTarget);

    const starting = connection.start({ recording: { mode: "record", path: dirTarget } });
    const startCall = await engine.next();
    engine.send({ jsonrpc: "2.0", id: startCall["id"], result: runStarted("run-throw-logger") });
    const run = await starting;

    const finishing = failure(run.finish());
    const finishCall = await engine.next();
    engine.send({
      jsonrpc: "2.0",
      id: finishCall["id"],
      error: {
        code: -32007,
        message: "engine internal failure",
        data: { code: "internal", retryable: false },
      },
    });
    await answerFailingRecordingSave(engine, "run-throw-logger");

    const err = await finishing;
    if (!(err instanceof GoodfetchError)) {
      throw new Error("expected GoodfetchError");
    }
    expect(err.code).toBe("internal");
    expect(warns).toHaveLength(1);
  });

  test("terminal run.progress() followed by non-detached run.close() publishes once without run.abort", async () => {
    const engine = playedEngine();
    const connection = await openDaemon(engine);
    const recordPath = join(folder, "progress-then-close.warc");

    const starting = connection.start({ recording: { mode: "record", path: recordPath } });
    const startCall = await engine.next();
    engine.send({ jsonrpc: "2.0", id: startCall["id"], result: runStarted("run-prog-close") });
    const run = await starting;

    const observed: string[] = [];
    const reading = (async () => {
      for await (const snap of run.progress()) {
        observed.push(snap.lifecycle);
      }
    })();

    const firstProgress = await engine.next();
    expect(firstProgress["method"]).toBe("run.progress");
    engine.send({
      jsonrpc: "2.0",
      id: firstProgress["id"],
      result: runProgress("run-prog-close", "running", { position: 1, last: false }),
    });

    const secondProgress = await engine.next();
    expect(secondProgress["method"]).toBe("run.progress");
    engine.send({
      jsonrpc: "2.0",
      id: secondProgress["id"],
      result: runProgress("run-prog-close", "finished", { position: 2, last: true }),
    });
    await reading;

    expect(observed).toEqual(["running", "finished"]);
    expect(saveCallsOn(engine)).toHaveLength(0);
    expect(existsSync(recordPath)).toBe(false);

    const closing = run.close();
    await answerRecordingSave(engine);
    await closing;

    expect(abortCallsOn(engine)).toHaveLength(0);
    expect(saveCallsOn(engine)).toHaveLength(1);
    expect(await readFile(recordPath, "utf8")).toBe(WARC_BODY);

    // Idempotent second close sends neither `run.abort` nor a second `recording.save_as`.
    await run.close();
    expect(abortCallsOn(engine)).toHaveLength(0);
    expect(saveCallsOn(engine)).toHaveLength(1);
  });

  test("non-terminal last run.progress() leaves Run running so run.close() still sends run.abort", async () => {
    const engine = playedEngine();
    const connection = await openDaemon(engine);
    const recordPath = join(folder, "progress-interrupted.warc");

    const starting = connection.start({ recording: { mode: "record", path: recordPath } });
    const startCall = await engine.next();
    engine.send({ jsonrpc: "2.0", id: startCall["id"], result: runStarted("run-prog-live") });
    const run = await starting;

    const reading = (async () => {
      for await (const snap of run.progress()) {
        expect(snap.lifecycle).toBe("running");
      }
    })();
    const progressCall = await engine.next();
    expect(progressCall["method"]).toBe("run.progress");
    engine.send({
      jsonrpc: "2.0",
      id: progressCall["id"],
      result: runProgress("run-prog-live", "running", {
        position: 1,
        last: true,
        writer: "none",
      }),
    });
    await reading;

    const closing = run.close();
    const abortCall = await engine.next();
    expect(abortCall["method"]).toBe("run.abort");
    engine.send({
      jsonrpc: "2.0",
      id: abortCall["id"],
      result: runReport("run-prog-live", "stopped"),
    });
    await answerRecordingSave(engine);
    await closing;

    expect(abortCallsOn(engine)).toHaveLength(1);
    expect(saveCallsOn(engine)).toHaveLength(1);
    expect(await readFile(recordPath, "utf8")).toBe(WARC_BODY);
  });

  test("detached Run after terminal run.progress() neither aborts nor publishes on run.close()", async () => {
    const engine = playedEngine();
    const connection = await openDaemon(engine);
    const recordPath = join(folder, "detached-progress-close.warc");

    const starting = connection.startRecipe("nightly-audit", {
      detached: true,
      recording: { mode: "record", path: recordPath },
    });
    const startCall = await engine.next();
    expect(startCall["method"]).toBe("recipe.start");
    engine.send({ jsonrpc: "2.0", id: startCall["id"], result: runStarted("run-detached") });
    const run = await starting;

    const reading = (async () => {
      for await (const snap of run.progress()) {
        expect(snap.lifecycle).toBe("finished");
      }
    })();
    const progressCall = await engine.next();
    engine.send({
      jsonrpc: "2.0",
      id: progressCall["id"],
      result: runProgress("run-detached", "finished", { position: 1, last: true }),
    });
    await reading;

    await run.close();
    expect(abortCallsOn(engine)).toHaveLength(0);
    expect(saveCallsOn(engine)).toHaveLength(0);
    expect(existsSync(recordPath)).toBe(false);
  });

  test.for([
    { code: "deadline_exceeded", wireClass: -32005 },
    { code: "run_in_use", wireClass: -32002 },
  ])(
    "non-terminal run.abort error $code inside run.close() writes nothing",
    async ({ code, wireClass }) => {
      const engine = playedEngine();
      const connection = await openDaemon(engine);
      const recordPath = join(folder, `close-abort-${code}.warc`);

      const starting = connection.start({ recording: { mode: "record", path: recordPath } });
      const startCall = await engine.next();
      engine.send({ jsonrpc: "2.0", id: startCall["id"], result: runStarted(`run-close-${code}`) });
      const run = await starting;

      const closing = failure(run.close());
      const abortCall = await engine.next();
      expect(abortCall["method"]).toBe("run.abort");
      engine.send({
        jsonrpc: "2.0",
        id: abortCall["id"],
        error: {
          code: wireClass,
          message: `run.abort failed non-terminally: ${code}`,
          data: { code, retryable: code === "deadline_exceeded" },
        },
      });

      const err = await closing;
      if (!(err instanceof GoodfetchError)) {
        throw new Error(`expected GoodfetchError for ${code}`);
      }
      expect(err.code).toBe(code);
      expect(saveCallsOn(engine)).toHaveLength(0);
      expect(existsSync(recordPath)).toBe(false);
    },
  );

  test("transport loss during run.abort inside run.close() writes nothing", async () => {
    const engine = playedEngine();
    const connection = await openDaemon(engine);
    const recordPath = join(folder, "close-abort-drop.warc");

    const starting = connection.start({ recording: { mode: "record", path: recordPath } });
    const startCall = await engine.next();
    engine.send({ jsonrpc: "2.0", id: startCall["id"], result: runStarted("run-close-drop") });
    const run = await starting;

    const closing = failure(run.close());
    const abortCall = await engine.next();
    expect(abortCall["method"]).toBe("run.abort");
    engine.end();

    const err = await closing;
    expect(err).toBeInstanceOf(GoodfetchError);
    expect(saveCallsOn(engine)).toHaveLength(0);
    expect(existsSync(recordPath)).toBe(false);
  });

  test("run.close() publishes once on terminal run.abort failure, preserving Run error precedence, RunWarning, and logger.warn", async () => {
    const { logger, warns } = recordingLogger();
    const engine = playedEngine();
    const connection = await openDaemon(engine, { logger });
    const dirTarget = join(folder, "close-abort-terminal-dir");
    await mkdir(dirTarget);

    const starting = connection.start({ recording: { mode: "record", path: dirTarget } });
    const startCall = await engine.next();
    engine.send({ jsonrpc: "2.0", id: startCall["id"], result: runStarted("run-close-term") });
    const run = await starting;

    const closing = failure(run.close());
    const abortCall = await engine.next();
    expect(abortCall["method"]).toBe("run.abort");
    engine.send({
      jsonrpc: "2.0",
      id: abortCall["id"],
      error: {
        code: -32006,
        message: "storage exhausted while stopping Run",
        data: { code: "resources_exhausted", retryable: false },
      },
    });

    await answerFailingRecordingSave(engine, "run-close-term");

    const err = await closing;
    if (!(err instanceof GoodfetchError)) {
      throw new Error("expected GoodfetchError");
    }
    expect(err.code).toBe("resources_exhausted");
    expect(saveCallsOn(engine)).toHaveLength(1);
    expect(warns).toHaveLength(1);
    expect(warns[0]?.fields).toMatchObject({
      runId: "run-close-term",
      code: "path_not_writable",
    });
  });

  test("run.close() writes nothing when run.abort replies Ok with lifecycle still running", async () => {
    const engine = playedEngine();
    const connection = await openDaemon(engine);
    const recordPath = join(folder, "close-abort-still-running.warc");

    const starting = connection.start({ recording: { mode: "record", path: recordPath } });
    const startCall = await engine.next();
    engine.send({
      jsonrpc: "2.0",
      id: startCall["id"],
      result: runStarted("run-close-still-live"),
    });
    const run = await starting;

    const closing = run.close();
    const abortCall = await engine.next();
    expect(abortCall["method"]).toBe("run.abort");
    engine.send({
      jsonrpc: "2.0",
      id: abortCall["id"],
      result: runReport("run-close-still-live", "running"),
    });
    await closing;

    expect(saveCallsOn(engine)).toHaveLength(0);
    expect(existsSync(recordPath)).toBe(false);
  });

  test("terminal run.progress() followed by non-detached run.close() surfaces write failure and reports RunWarning without run.abort", async () => {
    const engine = playedEngine();
    const connection = await openDaemon(engine);
    const dirTarget = join(folder, "progress-close-write-fail-dir");
    await mkdir(dirTarget);

    const starting = connection.start({ recording: { mode: "record", path: dirTarget } });
    const startCall = await engine.next();
    engine.send({ jsonrpc: "2.0", id: startCall["id"], result: runStarted("run-prog-fail") });
    const run = await starting;

    const reading = (async () => {
      for await (const snap of run.progress()) {
        expect(snap.lifecycle).toBe("finished");
      }
    })();
    const progressCall = await engine.next();
    engine.send({
      jsonrpc: "2.0",
      id: progressCall["id"],
      result: runProgress("run-prog-fail", "finished", { position: 1, last: true }),
    });
    await reading;

    const closing = failure(run.close());
    const warnRpc = await answerFailingRecordingSave(engine, "run-prog-fail");
    expect(warnRpc["params"]).toMatchObject({
      run_id: "run-prog-fail",
      code: "path_not_writable",
      path: dirTarget,
    });

    const err = await closing;
    expect(err).toBeInstanceOf(PathNotWritableError);
    expect(abortCallsOn(engine)).toHaveLength(0);
    expect(saveCallsOn(engine)).toHaveLength(1);
  });
});

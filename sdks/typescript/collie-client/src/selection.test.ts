// Multi-Run inspection, stopping with continuity & no-resend, and Needs you
// ordering (#4833 AC1/AC2/AC3/AC4) over an in-memory controlled peer.
import {
  playScript,
  protocolCounts,
  type InMemoryTransport,
  type PlayedScript,
} from "@goodfetch/test-support";
import { describe, expect, onTestFinished, test, vi } from "vitest";
import { playedEngine, type PlayedEngine } from "../tests/helpers/played-engine.ts";
import { ClientConnection } from "./client-connection.ts";
import { BaseConnection } from "./connection.ts";
import { refuseHandlersOnEdge } from "./edge-runtime.ts";
import { errorOfReply } from "./errors.ts";
import { isRecord } from "./framing.ts";
import {
  SchemaValidatorFailedError,
  SettingInvalidError,
  ValueInvalidError,
  collieErrorClasses,
  collieOperationClasses,
  collieOperationNames,
} from "./generated/index.ts";
import { inCall, isLocalValidationError, markLocalValidation, withFix } from "./goodfetch-error.ts";
import { KeyValueStore, type KeyValueStoreHost } from "./key-value-store.ts";
import { parse, type TypedSchema } from "./schema.ts";
import {
  RunSelection,
  classifyStartError,
  inspectRuns,
  newPlannedRunId,
  sortNeedsYouItems,
  stopRuns,
  type DispatchDecision,
  type StartSelectionOptions,
} from "./selection.ts";

class TestConnection extends BaseConnection {
  static wrap(connection: ClientConnection): TestConnection {
    return new TestConnection(connection);
  }
}

function paramsOf(message: Record<string, unknown>): Record<string, unknown> {
  return isRecord(message["params"]) ? message["params"] : {};
}

const collieClient = {
  needs: "collie",
  errorClasses: collieErrorClasses,
  operationNames: collieOperationNames,
} as const;

async function openScripted(
  played: PlayedScript,
  options: {
    readonly readable?: InMemoryTransport["readable"];
    readonly maxPendingCalls?: number;
  } = {},
): Promise<TestConnection> {
  const client = await ClientConnection.open({
    ...collieClient,
    transport: {
      readable: options.readable ?? played.transport.readable,
      writable: played.transport.writable,
    },
    bounds:
      options.maxPendingCalls === undefined
        ? undefined
        : { maxPendingCalls: options.maxPendingCalls },
  });
  const connection = TestConnection.wrap(client);
  onTestFinished(async () => {
    await connection.close();
    expect(played.done()).toEqual({ kind: "finished" });
  });
  return connection;
}

async function openPlayed(reopen?: () => Promise<PlayedEngine>): Promise<{
  readonly connection: TestConnection;
  readonly engine: PlayedEngine;
}> {
  const engine = playedEngine();
  const opening = ClientConnection.open({
    ...collieClient,
    transport: engine.transport,
    reconnect:
      reopen === undefined
        ? undefined
        : {
            operationClasses: collieOperationClasses,
            reopen: async () => (await reopen()).transport,
          },
  });
  const hello = await engine.next();
  expect(hello["method"]).toBe("hello");
  engine.send({
    id: hello["id"],
    result: {
      protocol_version: "0.1",
      product: "collie",
      product_version: "0.0.0",
      engine_instance: "0123456789abcdef",
    },
  });
  const client = await opening;
  const connection = TestConnection.wrap(client);
  onTestFinished(async () => {
    engine.end();
    await connection.close().catch(() => undefined);
  });
  return { connection, engine };
}

function wireRow(id: string) {
  return {
    run_id: id,
    location: `runs/${id}`,
    kind: "collie",
    needs: "collie",
    tags: [],
    lifecycle: id === "r-running" ? "running" : "finished",
    verdict: id === "r-running" ? null : "verified",
    completeness: id === "r-running" ? null : "complete",
    started_at: "2026-12-01T09:00:00Z",
    ended_at: id === "r-running" ? null : "2026-12-01T09:05:00Z",
    presence: id === "r-missing" ? "missing" : "present",
    replayed: false,
  };
}

function stringList(value: unknown): string[] {
  if (!Array.isArray(value)) {
    throw new TypeError("expected string array");
  }
  return value.map((item) => String(item));
}

function wireReport(runId: string, lifecycle: "finished" | "stopped") {
  return {
    run_id: runId,
    lifecycle,
    verdict: "verified",
    verdict_reasons: [],
    completeness: lifecycle === "finished" ? "complete" : "incomplete",
    completeness_reasons: [],
    started_at: "2026-12-01T09:00:00Z",
    ended_at: "2026-12-01T09:05:00Z",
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
    weakened: [],
    warnings: [],
  };
}

describe("inspectRuns and stopRuns (#4833)", () => {
  test("empty selections send zero wire calls", async () => {
    const { connection, engine } = await openPlayed();
    expect(await inspectRuns(connection, [])).toEqual([]);
    expect(await stopRuns(connection, [])).toEqual([]);
    expect(engine.written).toHaveLength(1);
  });

  test("inspectRuns preserves missing/erased rows, separate axes, and reports authorization denial without leaking results", async () => {
    const { connection, engine } = await openPlayed();

    const inspecting = inspectRuns(connection, ["r-active", "r-missing", "r-erased", "r-absent"]);
    const listReq = await engine.next();
    expect(listReq["method"]).toBe("run.list");
    expect(paramsOf(listReq)["run_ids"]).toEqual(["r-active", "r-missing", "r-erased", "r-absent"]);
    engine.send({
      id: listReq["id"],
      result: {
        runs: [
          {
            run_id: "r-active",
            location: "runs/r-active",
            kind: "collie",
            needs: "collie",
            tags: [],
            lifecycle: "running",
            started_at: "2026-12-01T09:00:00Z",
            presence: "present",
            replayed: false,
            run_instance: "00000000000000000000000000000001",
          },
          {
            run_id: "r-missing",
            location: "runs/r-missing",
            kind: "collie",
            needs: "collie",
            tags: [],
            lifecycle: "stopped",
            verdict: "rejected",
            completeness: "incomplete",
            started_at: "2026-12-01T09:00:00Z",
            ended_at: "2026-12-01T09:02:00Z",
            presence: "missing",
            replayed: false,
          },
          {
            run_id: "r-erased",
            location: "runs/r-erased",
            kind: "collie",
            needs: "collie",
            tags: [],
            lifecycle: "finished",
            verdict: "verified",
            completeness: "unverified",
            started_at: "2026-12-01T09:00:00Z",
            ended_at: "2026-12-01T09:03:00Z",
            presence: "erased",
            replayed: false,
          },
        ],
      },
    });

    const outcomes = await inspecting;
    expect(outcomes.map((outcome) => outcome.kind)).toEqual([
      "inspected",
      "inspected",
      "inspected",
      "notFound",
    ]);
    expect(outcomes[0]).toMatchObject({
      kind: "inspected",
      runId: "r-active",
      row: { lifecycle: "running", runInstance: "00000000000000000000000000000001" },
    });
    expect(outcomes[1]).toMatchObject({
      kind: "inspected",
      runId: "r-missing",
      row: {
        lifecycle: "stopped",
        verdict: "rejected",
        completeness: "incomplete",
        presence: "missing",
      },
    });
    expect(outcomes[2]).toMatchObject({
      kind: "inspected",
      runId: "r-erased",
      row: {
        lifecycle: "finished",
        verdict: "verified",
        completeness: "unverified",
        presence: "erased",
      },
    });

    const deniedInspect = inspectRuns(connection, ["r-secret"]);
    const deniedReq = await engine.next();
    engine.send({
      id: deniedReq["id"],
      error: {
        code: -32000,
        message: "Token revoked",
        data: {
          code: "token_not_authorized",
          group: "program",
          retryable: false,
          details: { reason: "revoked" },
        },
      },
    });
    const denied = await deniedInspect;
    expect(denied).toHaveLength(1);
    expect(denied[0]?.kind).toBe("denied");
  });

  test("inspectRuns batches >256 deduplicated IDs with include_report, zero run.report, decodes unavailable errors, and cancels between batches", async () => {
    const { connection, engine } = await openPlayed();

    const input: string[] = ["r-corrupt", "r-denied-report", "r-running", "r-missing", "r-absent"];
    for (let i = 0; i < 255; i += 1) {
      input.push(`r-${String(i).padStart(3, "0")}`);
    }
    // Total unique = 260 -> 2 batches (256 + 4). Append duplicates at tail.
    input.push("r-000", "r-corrupt", "r-254");
    expect(input).toHaveLength(263);

    const inspecting = inspectRuns(connection, input, { includeReport: true });

    const req1 = await engine.next();
    expect(req1["method"]).toBe("run.list");
    const params1 = paramsOf(req1);
    expect(params1["include_report"]).toBe(true);
    const ids1 = stringList(params1["run_ids"]);
    expect(ids1).toHaveLength(256);
    const reports1: Record<string, unknown> = {};
    const runs1 = ids1
      .filter((id) => id !== "r-absent")
      .map((id) => {
        if (id === "r-corrupt") {
          reports1[id] = {
            status: "unavailable",
            error: {
              code: -32007,
              message: "corrupt run report",
              data: { code: "run_state_corrupt", retryable: false },
            },
          };
        } else if (id === "r-denied-report") {
          reports1[id] = {
            status: "unavailable",
            error: {
              code: -32002,
              message: "report denied",
              data: { code: "token_not_authorized", retryable: false },
            },
          };
        } else if (id !== "r-running" && id !== "r-missing") {
          reports1[id] = { status: "available", report: wireReport(id, "finished") };
        }
        return wireRow(id);
      });
    engine.send({ id: req1["id"], result: { runs: runs1, reports: reports1 } });

    const req2 = await engine.next();
    expect(req2["method"]).toBe("run.list");
    const params2 = paramsOf(req2);
    expect(params2["include_report"]).toBe(true);
    const ids2 = stringList(params2["run_ids"]);
    expect(ids2).toHaveLength(4);
    const reports2: Record<string, unknown> = {};
    const runs2 = ids2.map((id) => {
      reports2[id] = { status: "available", report: wireReport(id, "finished") };
      return wireRow(id);
    });
    engine.send({ id: req2["id"], result: { runs: runs2, reports: reports2 } });

    const outcomes = await inspecting;
    expect(outcomes).toHaveLength(263);
    expect(outcomes[0]).toMatchObject({
      kind: "inspected",
      runId: "r-corrupt",
      reportError: { code: "run_state_corrupt" },
    });
    expect(outcomes[0]?.kind === "inspected" ? outcomes[0].report : "unexpected").toBeUndefined();
    expect(outcomes[1]).toMatchObject({
      kind: "denied",
      runId: "r-denied-report",
      error: { code: "token_not_authorized" },
    });
    expect(outcomes[2]).toMatchObject({
      kind: "inspected",
      runId: "r-running",
      row: { lifecycle: "running" },
    });
    expect(outcomes[2]?.kind === "inspected" ? outcomes[2].report : "unexpected").toBeUndefined();
    expect(outcomes[3]).toMatchObject({
      kind: "inspected",
      runId: "r-missing",
      row: { presence: "missing" },
    });
    expect(outcomes[3]?.kind === "inspected" ? outcomes[3].report : "unexpected").toBeUndefined();
    expect(outcomes[4]).toEqual({ kind: "notFound", runId: "r-absent" });
    expect(outcomes[5]).toMatchObject({
      kind: "inspected",
      runId: "r-000",
      report: { runId: "r-000", lifecycle: "finished" },
    });
    expect(outcomes[260]).toMatchObject({
      kind: "inspected",
      runId: "r-000",
      report: { runId: "r-000" },
    });
    expect(outcomes[261]).toMatchObject({
      kind: "inspected",
      runId: "r-corrupt",
      reportError: { code: "run_state_corrupt" },
    });
    expect(outcomes[262]).toMatchObject({
      kind: "inspected",
      runId: "r-254",
      report: { runId: "r-254" },
    });

    expect(engine.written.filter((frame) => frame["method"] === "run.report")).toHaveLength(0);
    expect(engine.written.filter((frame) => frame["method"] === "run.list")).toHaveLength(2);

    const cancel = new AbortController();
    const origCall = connection.call.bind(connection);
    const spy = vi.spyOn(connection, "call").mockImplementation(async (operation, params, opts) => {
      const result = await origCall(operation, params, opts);
      cancel.abort(new DOMException("stop before batch 2", "AbortError"));
      return result;
    });
    let cancelledOutcomes;
    try {
      const cancelInspect = inspectRuns(connection, input, {
        includeReport: true,
        signal: cancel.signal,
      });
      const batch1Req = await engine.next();
      expect(batch1Req["method"]).toBe("run.list");
      engine.send({ id: batch1Req["id"], result: { runs: runs1, reports: reports1 } });
      cancelledOutcomes = await cancelInspect;
    } finally {
      spy.mockRestore();
    }
    expect(cancelledOutcomes).toHaveLength(263);
    expect(cancelledOutcomes[5]).toMatchObject({ kind: "inspected", runId: "r-000" });
    expect(cancelledOutcomes[260]).toMatchObject({ kind: "inspected", runId: "r-000" });
    expect(cancelledOutcomes[256]).toMatchObject({ kind: "cancelled", runId: "r-251" });
    expect(cancelledOutcomes[262]).toMatchObject({ kind: "cancelled", runId: "r-254" });
    expect(engine.written.filter((frame) => frame["method"] === "run.list")).toHaveLength(3);
  });

  test("classifyStartError reads internal local-validation origin marker across copies with zero public properties", () => {
    const localMarked = markLocalValidation(
      new SettingInvalidError("bad timeout", { details: { key: "timeout" } }),
    );
    // Symbol marker adds zero enumerable or string-keyed public properties (ADR 0079).
    expect(Object.keys(localMarked)).not.toContain("localValidation");
    expect(Object.getOwnPropertyNames(localMarked)).not.toContain("localValidation");
    expect(isLocalValidationError(localMarked)).toBe(true);

    const copied = withFix(inCall(localMarked, "run.start", collieOperationNames), "fix it");
    expect(isLocalValidationError(copied)).toBe(true);
    expect(classifyStartError(copied, false, false)).toEqual({
      kind: "unsent",
      reason: { kind: "invalidInput" },
    });

    let edgeError: unknown;
    try {
      refuseHandlersOnEdge({
        operation: "crawl.start",
        names: collieOperationNames,
        handlerKind: "crawl_handler",
        handlers: "the crawl's handlers",
        runtime: "cloudflare_workers",
      });
    } catch (error) {
      edgeError = error;
    }
    expect(isLocalValidationError(edgeError)).toBe(true);
    expect(classifyStartError(edgeError, false, false)).toEqual({
      kind: "unsent",
      reason: { kind: "invalidInput" },
    });

    const unmarked = new ValueInvalidError("runtime stored value mismatch", {
      details: { key: "k" },
    });
    expect(isLocalValidationError(unmarked)).toBe(false);
    expect(classifyStartError(unmarked, false, false)).toEqual({ kind: "uncertain" });

    const fromEngine = errorOfReply(
      {
        code: -32001,
        message: "engine refused setting",
        data: { code: "setting_invalid", retryable: false },
      },
      collieErrorClasses,
    );
    expect(isLocalValidationError(fromEngine)).toBe(false);
    expect(classifyStartError(fromEngine, true, false)).toMatchObject({ kind: "refused" });
  });

  test("parse and KeyValueStore mark pre-send SchemaValidatorFailedError as local validation while leaving post-receive unmarked", async () => {
    const throwingSchema: TypedSchema<{ readonly a: number }, { readonly a: number }> = {
      "~standard": {
        version: 1,
        vendor: "test",
        validate: () => {
          throw new Error("validator exploded");
        },
        jsonSchema: {
          input: () => ({ type: "object", title: "ThrowingStoreValue" }),
          output: () => ({ type: "object", title: "ThrowingStoreValue" }),
        },
      },
    };

    let preSendError: unknown;
    try {
      await parse(throwingSchema, { a: 1 }, { localValidation: true });
    } catch (error) {
      preSendError = error;
    }
    expect(preSendError).toBeInstanceOf(SchemaValidatorFailedError);
    expect(isLocalValidationError(preSendError)).toBe(true);
    expect(classifyStartError(preSendError, false, false)).toEqual({
      kind: "unsent",
      reason: { kind: "invalidInput" },
    });

    let postReceiveError: unknown;
    try {
      await parse(throwingSchema, { a: 1 });
    } catch (error) {
      postReceiveError = error;
    }
    expect(postReceiveError).toBeInstanceOf(SchemaValidatorFailedError);
    expect(isLocalValidationError(postReceiveError)).toBe(false);
    expect(classifyStartError(postReceiveError, false, false)).toEqual({ kind: "uncertain" });

    let setCalled = false;
    const host: KeyValueStoreHost = {
      get: async () => ({ a: 1 }),
      set: async () => {
        setCalled = true;
      },
      getBytes: async () => null,
      setBytes: async () => {},
      delete: async () => false,
      keys: () => {
        throw new Error("unexpected keys");
      },
    };
    const store = new KeyValueStore(host, "run-1", () => {});

    let kvSetError: unknown;
    try {
      await store.set("k", { a: 1 }, throwingSchema);
    } catch (error) {
      kvSetError = error;
    }
    expect(setCalled).toBe(false);
    expect(kvSetError).toBeInstanceOf(SchemaValidatorFailedError);
    expect(isLocalValidationError(kvSetError)).toBe(true);
    expect(classifyStartError(kvSetError, false, false)).toEqual({
      kind: "unsent",
      reason: { kind: "invalidInput" },
    });

    let kvGetError: unknown;
    try {
      await store.get("k", throwingSchema);
    } catch (error) {
      kvGetError = error;
    }
    expect(kvGetError).toBeInstanceOf(SchemaValidatorFailedError);
    expect(isLocalValidationError(kvGetError)).toBe(false);
    expect(classifyStartError(kvGetError, false, false)).toEqual({ kind: "uncertain" });
  });

  test("stopRuns preserves finished reports, rejects continuity mismatch, and distinguishes unsent on midway cancel with zero starts or retries", async () => {
    const { connection, engine } = await openPlayed();
    const cancel = new AbortController();

    const stopping = stopRuns(
      connection,
      [
        { runId: "r-completed", expectedInstance: "00000000000000000000000000000001" },
        { runId: "r-replaced", expectedInstance: "00000000000000000000000000000002" },
        { runId: "r-cancelled-midway", expectedInstance: "00000000000000000000000000000003" },
        { runId: "r-unsent", expectedInstance: "00000000000000000000000000000004" },
      ],
      { signal: cancel.signal },
    );

    const stop1 = await engine.next();
    expect(stop1["method"]).toBe("run.stop");
    expect(paramsOf(stop1)).toMatchObject({
      run_id: "r-completed",
      expected_instance: "00000000000000000000000000000001",
    });
    engine.send({ id: stop1["id"], result: wireReport("r-completed", "finished") });

    const stop2 = await engine.next();
    expect(paramsOf(stop2)).toMatchObject({
      run_id: "r-replaced",
      expected_instance: "00000000000000000000000000000002",
    });
    engine.send({
      id: stop2["id"],
      error: {
        code: -32000,
        message: "Run was replaced",
        data: {
          code: "run_conflict",
          group: "program",
          retryable: false,
          details: { run_id: "r-replaced", differences: [], reason: "run_replaced" },
        },
      },
    });

    const stop3 = await engine.next();
    expect(paramsOf(stop3)["run_id"]).toBe("r-cancelled-midway");
    cancel.abort(new DOMException("operator cancelled", "AbortError"));

    const outcomes = await stopping;
    expect(outcomes.map((outcome) => [outcome.runId, outcome.kind])).toEqual([
      ["r-completed", "stopped"],
      ["r-replaced", "refused"],
      ["r-cancelled-midway", "uncertain"],
      ["r-unsent", "unsent"],
    ]);
    expect(outcomes[0]).toMatchObject({ kind: "stopped", report: { lifecycle: "finished" } });
    expect(outcomes[1]).toMatchObject({ kind: "refused", continuityFailed: true });
    const methods = engine.written.map((frame) => frame["method"]);
    expect(methods.filter((method) => method === "run.start")).toEqual([]);
    expect(methods.filter((method) => method === "run.stop")).toHaveLength(3);
  });

  test("stopRuns suppresses automatic transport resend across reconnect (resend: false)", async () => {
    const second = playedEngine();
    const { connection, engine: first } = await openPlayed(async () => second);

    const stopping = stopRuns(connection, [
      { runId: "r-drop", expectedInstance: "000000000000000000000000000000aa" },
    ]);

    const stop1 = await first.next();
    expect(stop1["method"]).toBe("run.stop");
    first.end();
    const secondHello = await second.next();
    expect(secondHello["method"]).toBe("hello");
    second.send({
      id: secondHello["id"],
      result: {
        protocol_version: "0.1",
        product: "collie",
        product_version: "0.0.0",
        engine_instance: "0123456789abcdef",
      },
    });

    const outcomes = await stopping;
    expect(outcomes).toHaveLength(1);
    expect(outcomes[0]?.kind).toBe("uncertain");
    const secondMethods = second.written.map((frame) => frame["method"]);
    expect(secondMethods).toEqual(["hello"]);
    second.end();
  });

  test("sortNeedsYouItems orders by parsed timestamp across offsets then ID", () => {
    const sorted = sortNeedsYouItems([
      { id: "b-later", since: new Date("2026-11-03T09:30:00.600Z") },
      { id: "z-earliest", since: "2026-11-03T11:30:00.500+02:00" },
      { id: "a-tie", since: new Date("2026-11-03T09:30:00.500Z") },
    ]);
    expect(sorted.map((item) => item.id)).toEqual(["a-tie", "z-earliest", "b-later"]);
  });
});

function wireRunStarted(runId: string) {
  return {
    run_id: runId,
    lifecycle: "running",
    started_at: "2026-12-01T09:00:00Z",
    started_as: "new",
    needs: "collie",
  };
}

function twoSelectedRuns(): RunSelection {
  const selection = new RunSelection();
  selection.addWithRunId("nightly", { kind: { kind: "run" }, tags: ["shop"] });
  selection.addWithRunId("queued", { kind: { kind: "run" } });
  return selection;
}

function waitForStart(played: PlayedScript): Promise<void> {
  return played.until((messages) => protocolCounts(messages).requests.includes("run.start"));
}

describe("RunSelection (#4832)", () => {
  test("newPlannedRunId emits distinct 26-char lowercase Crockford Base32 ULIDs", () => {
    const seen = new Set<string>();
    for (let index = 0; index < 128; index += 1) {
      const id = newPlannedRunId();
      expect(id).toMatch(/^[0-9a-hjkmnp-tv-z]{26}$/);
      expect(seen.has(id)).toBe(false);
      seen.add(id);
    }
  });

  test("empty selection and stale review send zero wire calls, and entries stay deeply isolated", async () => {
    const { connection, engine } = await openPlayed();

    const empty = new RunSelection();
    const emptyReview = empty.review();
    expect(await empty.start(emptyReview, connection)).toEqual([]);
    expect(engine.written).toHaveLength(1);

    const sharedTags = ["shared"];
    const sharedCreds: Record<string, string> = { account: "a" };
    const sharedSettings = { timeout: { navigation: 15_000 } };

    const selection = new RunSelection();
    const p0 = selection.add({
      kind: { kind: "run" },
      label: "acct-a",
      tags: sharedTags,
      settings: sharedSettings,
      sessionName: "sess-a",
      credentials: sharedCreds,
      effectApprovals: ["submit-order"],
    });
    const p1 = selection.add({
      kind: { kind: "recipe", recipe: "checkout", detached: true },
      label: "acct-b",
      tags: sharedTags,
      settings: sharedSettings,
      sessionName: "sess-b",
      credentials: { account: "b" },
      effectApprovals: ["submit-order"],
    });
    const p2 = selection.add({ kind: { kind: "run" }, label: "deselected" });
    selection.deselect(p2);

    sharedTags.push("leaked");
    sharedCreds["account"] = "mutated";
    sharedSettings.timeout.navigation = 99_999;

    const review = selection.review();
    expect(review.planned).toHaveLength(2);
    expect(review.planned[0]?.runId).not.toBe(review.planned[1]?.runId);
    expect(review.planned[0]?.spec.tags).toEqual(["shared"]);
    expect(review.planned[0]?.spec.credentials).toEqual({ account: "a" });
    expect(review.planned[0]?.spec.settings).toEqual({ timeout: { navigation: 15_000 } });
    expect(review.planned[1]?.spec.credentials).toEqual({ account: "b" });

    selection.setEffectApprovals(p0, ["submit-order", "send-receipt"]);
    await expect(selection.start(review, connection)).rejects.toMatchObject({
      code: "invalid_params",
    });
    expect(engine.written).toHaveLength(1); // Still only hello

    const revBefore = selection.revision;
    const existingId = selection.plannedRunId(p1);
    expect(existingId).toBeDefined();
    expect(() => selection.addWithRunId(existingId ?? "", { kind: { kind: "run" } })).toThrow(
      /already assigned/,
    );
    expect(selection.revision).toBe(revBefore);
  });

  test("preserves detached on recipe.start & catalog_run.start, rechecks authorize pre-dispatch, and reports mixed outcomes", async () => {
    const { connection, engine } = await openPlayed();

    const selection = new RunSelection();
    const p0 = selection.add({
      kind: { kind: "recipe", recipe: "daily-sync", detached: true },
      tags: ["nightly"],
      effectApprovals: ["write-report"],
    });
    const p1 = selection.add({
      kind: {
        kind: "catalogRun",
        target: { kind: "plan_replay", plan: "checkout.plan.json" },
        detached: true,
      },
      effectApprovals: ["submit-order"],
    });
    const p2 = selection.add({
      kind: { kind: "run" },
      effectApprovals: ["submit-order"],
    });
    const review = selection.review();
    const id0 = review.planned[0]?.runId ?? "";
    const id1 = review.planned[1]?.runId ?? "";
    const id2 = review.planned[2]?.runId ?? "";

    const seenPositions: number[] = [];
    const starting = selection.start(review, connection, {
      authorize: (planned): DispatchDecision => {
        seenPositions.push(planned.position);
        if (planned.position === p2) {
          return {
            kind: "deny",
            reason: {
              kind: "effectApprovalRevoked",
              effect: "submit-order",
              reason: "revoked before dispatch",
            },
          };
        }
        return { kind: "allow" };
      },
    });

    const req0 = await engine.next();
    expect(req0["method"]).toBe("recipe.start");
    expect(paramsOf(req0)).toMatchObject({
      recipe: "daily-sync",
      run_id: id0,
      detached: true,
      tags: ["nightly"],
    });
    engine.send({ id: req0["id"], result: wireRunStarted(id0) });

    const req1 = await engine.next();
    expect(req1["method"]).toBe("catalog_run.start");
    expect(paramsOf(req1)).toMatchObject({
      run_id: id1,
      detached: true,
    });
    engine.send({
      id: req1["id"],
      error: {
        code: -32000,
        message: "Detach unsupported on attached engine",
        data: {
          code: "detach_unsupported",
          group: "program",
          retryable: false,
          details: { target: "catalog_run" },
        },
      },
    });

    const outcomes = await starting;
    expect(seenPositions).toEqual([p0, p1, p2]);
    expect(outcomes.map((o) => [o.position, o.runId, o.kind])).toEqual([
      [p0, id0, "started"],
      [p1, id1, "refused"],
      [p2, id2, "unsent"],
    ]);
    expect(outcomes[2]).toMatchObject({
      kind: "unsent",
      reason: {
        kind: "effectApprovalRevoked",
        effect: "submit-order",
        reason: "revoked before dispatch",
      },
    });
    const methods = engine.written.map((frame) => frame["method"]);
    expect(methods).toEqual(["hello", "recipe.start", "catalog_run.start"]);
  });

  test("dropped reply + reconnect produces uncertain with 0 replays for RunSelection while direct start still replays", async () => {
    const second = playedEngine();
    let reopened = false;
    const { connection, engine: first } = await openPlayed(async () => {
      if (reopened) {
        throw new Error("no third transport");
      }
      reopened = true;
      return second;
    });

    const selection = new RunSelection();
    selection.add({ kind: { kind: "run" } });
    const review = selection.review();
    const plannedId = review.planned[0]?.runId ?? "";

    const selectionStarting = selection.start(review, connection);
    const directStarting = connection.start({ runId: "01j00000000000000000000001" });

    const req1 = await first.next();
    const req2 = await first.next();
    expect([req1["method"], req2["method"]]).toEqual(["run.start", "run.start"]);

    first.end();

    const secondHello = await second.next();
    expect(secondHello["method"]).toBe("hello");
    second.send({
      id: secondHello["id"],
      result: {
        protocol_version: "0.1",
        product: "collie",
        product_version: "0.0.0",
        engine_instance: "0123456789abcdef",
      },
    });

    const replayed = await second.next();
    expect(replayed["method"]).toBe("run.start");
    expect(paramsOf(replayed)["run_id"]).toBe("01j00000000000000000000001");
    second.send({ id: replayed["id"], result: wireRunStarted("01j00000000000000000000001") });

    const [outcomes, directRun] = await Promise.all([selectionStarting, directStarting]);
    expect(directRun.id()).toBe("01j00000000000000000000001");
    expect(outcomes).toHaveLength(1);
    expect(outcomes[0]).toMatchObject({ kind: "uncertain", runId: plannedId });

    const secondStarts = second.written.filter((frame) => frame["method"] === "run.start");
    expect(secondStarts).toHaveLength(1);
    expect(paramsOf(secondStarts[0] ?? {})["run_id"]).toBe("01j00000000000000000000001");

    const closing = connection.close();
    const abortReq = await second.next();
    if (abortReq["method"] === "run.abort") {
      second.send({
        id: abortReq["id"],
        result: wireReport("01j00000000000000000000001", "stopped"),
      });
    }
    second.end();
    await closing;
  });

  test("NaN concurrency still returns one ordered decision per reviewed Run", async () => {
    const played = playScript("connect/reached-attached.json");
    const connection = await openScripted(played);
    const selection = new RunSelection();
    selection.addWithRunId("first", { kind: { kind: "run" } });
    selection.addWithRunId("second", { kind: { kind: "run" } });
    const review = selection.review();

    const outcomes = await selection.start(review, connection, {
      maxConcurrency: Number.NaN,
      authorize: () => ({
        kind: "deny",
        reason: { kind: "permissionRevoked", reason: "access expired" },
      }),
    });

    expect(outcomes).toEqual([
      {
        position: 0,
        runId: "first",
        kind: "unsent",
        reason: { kind: "permissionRevoked", reason: "access expired" },
      },
      {
        position: 1,
        runId: "second",
        kind: "unsent",
        reason: { kind: "permissionRevoked", reason: "access expired" },
      },
    ]);
    expect(protocolCounts(played.messages).requests).toEqual(["hello"]);
  });

  test.for([
    { aborted: "original", outcome: "uncertain", script: "run/cancelled-during-a-start.json" },
    { aborted: "replacement", outcome: "started", script: "run/closed-while-running.json" },
  ] as const)(
    "cancels a queued Run before authorization when the $aborted signal aborts",
    async ({ aborted, outcome, script }) => {
      const played = playScript(script);
      const release = Promise.withResolvers<void>();
      // The script can reply immediately, before the caller can replace the signal.
      const readable = played.transport.readable.pipeThrough(
        new TransformStream<Uint8Array, Uint8Array>({
          async transform(chunk, controller) {
            if (protocolCounts(played.messages).requests.includes("run.start")) {
              await release.promise;
            }
            controller.enqueue(chunk);
          },
        }),
      );
      const connection = await openScripted(played, { readable });
      const selection = twoSelectedRuns();
      const review = selection.review();
      const signals = { original: new AbortController(), replacement: new AbortController() };
      const options = {
        signal: signals.original.signal,
        authorize: ({ position }) => {
          expect(position).toBe(0);
          return { kind: "allow" };
        },
      } satisfies StartSelectionOptions;

      const starting = selection.start(review, connection, options);
      try {
        await waitForStart(played);
        options.signal = signals.replacement.signal;
        signals[aborted].abort();
      } finally {
        release.resolve();
      }

      expect(await starting).toMatchObject([
        { position: 0, runId: "nightly", kind: outcome },
        { position: 1, runId: "queued", kind: "unsent", reason: { kind: "cancelled" } },
      ]);
      expect(
        protocolCounts(played.messages).requests.filter((method) => method === "run.start"),
      ).toHaveLength(1);
    },
  );

  test("a queued Run expires while the first start occupies the only call slot", async () => {
    const played = playScript("run/cancelled-during-a-start.json");
    const connection = await openScripted(played);
    const selection = twoSelectedRuns();

    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    try {
      const starting = selection.start(selection.review(), connection, {
        maxConcurrency: 2,
        dispatchTimeout: 80,
      });
      await waitForStart(played);
      await vi.advanceTimersByTimeAsync(80);
      expect(await starting).toMatchObject([
        { runId: "nightly", kind: "uncertain" },
        {
          runId: "queued",
          kind: "unsent",
          reason: { kind: "queueExpired", waitedFor: "calls_in_flight" },
        },
      ]);
    } finally {
      vi.useRealTimers();
    }
  });

  test("cancelling an active start leaves the Run waiting for a call slot unsent", async () => {
    const played = playScript("run/cancelled-during-a-start.json");
    const connection = await openScripted(played);
    const selection = twoSelectedRuns();
    const cancel = new AbortController();
    const starting = selection.start(selection.review(), connection, {
      maxConcurrency: 2,
      signal: cancel.signal,
    });
    await waitForStart(played);
    cancel.abort(new DOMException("operator stop", "AbortError"));

    expect(await starting).toMatchObject([
      { runId: "nightly", kind: "uncertain" },
      { runId: "queued", kind: "unsent", reason: { kind: "cancelled" } },
    ]);
  });

  test("the pending call limit leaves the second selected Run unsent", async () => {
    const played = playScript("run/closed-while-running.json");
    const connection = await openScripted(played, { maxPendingCalls: 1 });
    const selection = twoSelectedRuns();
    const outcomes = await selection.start(selection.review(), connection, { maxConcurrency: 2 });
    expect(outcomes).toMatchObject([
      { runId: "nightly", kind: "started" },
      { runId: "queued", kind: "unsent", reason: { kind: "overloaded" } },
    ]);
  });
});

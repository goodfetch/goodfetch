// Multi-Run inspection, stopping with continuity & no-resend, and Needs you
// ordering (#4833 AC1/AC2/AC3/AC4) over an in-memory controlled peer.
import { describe, expect, onTestFinished, test } from "vitest";
import { playedEngine, type PlayedEngine } from "../tests/helpers/played-engine.ts";
import { ClientConnection } from "./client-connection.ts";
import { BaseConnection } from "./connection.ts";
import { isRecord } from "./framing.ts";
import {
  collieErrorClasses,
  collieOperationClasses,
  collieOperationNames,
} from "./generated/index.ts";
import { inspectRuns, sortNeedsYouItems, stopRuns } from "./selection.ts";

class TestConnection extends BaseConnection {
  constructor(connection: ClientConnection) {
    super(connection);
  }
}

function paramsOf(message: Record<string, unknown>): Record<string, unknown> {
  return isRecord(message["params"]) ? message["params"] : {};
}

async function openPlayed(reopen?: () => Promise<PlayedEngine>): Promise<{
  readonly connection: TestConnection;
  readonly engine: PlayedEngine;
}> {
  const engine = playedEngine();
  const opening = ClientConnection.open({
    transport: engine.transport,
    needs: "collie",
    errorClasses: collieErrorClasses,
    operationNames: collieOperationNames,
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
  const connection = new TestConnection(client);
  onTestFinished(async () => {
    engine.end();
    await connection.close().catch(() => undefined);
  });
  return { connection, engine };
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
    expect(engine.written).toHaveLength(1); // Only hello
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

    // Denied lookup reports denied per ID without leaking any row or report.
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
    // Natural completion raced with stop -> preserves finished report!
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
    // Cancel while stop3 is in flight: stop3 becomes uncertain, stop4 is unsent!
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
    // Zero run.start calls and zero fourth stop calls sent on the wire!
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
    // Drop the link before replying to run.stop; reconnect succeeds on `second`.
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
    // Verify ZERO automatic resend of run.stop reached the reconnected engine!
    const secondMethods = second.written.map((frame) => frame["method"]);
    expect(secondMethods).toEqual(["hello"]);
    second.end();
  });

  test("sortNeedsYouItems orders by parsed timestamp across offsets then ID", () => {
    const sorted = sortNeedsYouItems([
      { id: "b-later", since: new Date("2026-11-03T09:30:00.600Z") },
      { id: "z-earliest", since: "2026-11-03T11:30:00.500+02:00" as unknown as Date },
      { id: "a-tie", since: new Date("2026-11-03T09:30:00.500Z") },
    ]);
    expect(sorted.map((item) => item.id)).toEqual(["a-tie", "z-earliest", "b-later"]);
  });
});

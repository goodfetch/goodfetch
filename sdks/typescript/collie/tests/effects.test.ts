// Declared Effects (`run.effect`, ADR 0106; issue 1287), played on the
// Scripted engine attached and as a Daemon.
import {
  CallCancelledError,
  Collie,
  EffectKeyInvalidError,
  EffectKeyReusedError,
  EffectOutputInvalidError,
  EffectUncertainError,
  PageError,
  ProgramError,
  type EffectResult,
} from "@goodfetch/collie";
import {
  type ClientCaseRecord,
  failure,
  recordingLogger,
  scriptedEngineEnv,
  startScriptedDaemon,
  test,
} from "@goodfetch/test-support";
import { describe, expect } from "vitest";

const RUN_ID = "01ke6p4ym0j8x3v5wq2rtbn7hc";
const COVERS_TAGS = [
  "story:11-134",
  "story:11-135",
  "story:11-136",
  "story:11-137",
  "operation:effect.open",
  "operation:effect.close",
  "error:effect_key_invalid",
  "error:effect_key_reused",
  "error:effect_output_invalid",
  "error:effect_uncertain",
] as const;

interface OrderOutput {
  readonly order_id: string;
}

interface NotifyOutput {
  readonly sent: boolean;
}

interface Played {
  readonly firstResult: EffectResult<OrderOutput>;
  readonly firstEffectKey: string;
  readonly firstIdempotencyKey: string;
  readonly journalResult: EffectResult<OrderOutput>;
  readonly journalBodyRuns: number;
  readonly uncertainFromClose: unknown;
  readonly uncertainOnNextOpen: unknown;
  readonly reconciledResult: EffectResult<OrderOutput>;
  readonly reconciledBodyRuns: number;
  readonly repeatableFirstErr: unknown;
  readonly repeatableSecondResult: EffectResult<NotifyOutput>;
  readonly repeatableKeys: readonly string[];
  readonly keyInvalidErr: unknown;
  readonly keyReusedErr: unknown;
  readonly outputInvalidErr: unknown;
  readonly cancelledErr: unknown;
  readonly warned: readonly string[];
}

async function play(
  open: (logger: ReturnType<typeof recordingLogger>["logger"]) => Promise<Collie>,
): Promise<Played> {
  const { logger, warned } = recordingLogger();
  const collie = await open(logger);
  const run = await collie.start({ runId: RUN_ID });

  let firstEffectKey = "";
  let firstIdempotencyKey = "";
  const firstResult = await run.effect("order-1", async (effect) => {
    firstEffectKey = effect.key;
    firstIdempotencyKey = effect.idempotencyKey;
    return { order_id: "ord-42" };
  });

  let journalBodyRuns = 0;
  const journalResult = await run.effect<OrderOutput>("order-1", async () => {
    journalBodyRuns += 1;
    return { order_id: "should-not-run" };
  });

  const gatewayErr = new Error("gateway timeout");
  const uncertainFromClose = await failure(
    run.effect<OrderOutput>("charge-1", async () => {
      throw gatewayErr;
    }),
  );
  const uncertainOnNextOpen = await failure(
    run.effect<OrderOutput>("charge-1", async () => ({ order_id: "never" })),
  );

  let reconciledBodyRuns = 0;
  const reconciledResult = await run.effect<OrderOutput>("charge-1", async () => {
    reconciledBodyRuns += 1;
    return { order_id: "never" };
  });

  const repeatableKeys: string[] = [];
  const transientErr = new Error("temporary network blip");
  const repeatableFirstErr = await failure(
    run.effect<NotifyOutput>(
      "notify-1",
      async (effect) => {
        repeatableKeys.push(effect.idempotencyKey);
        throw transientErr;
      },
      { repeatable: true },
    ),
  );
  const repeatableSecondResult = await run.effect<NotifyOutput>(
    "notify-1",
    async (effect) => {
      repeatableKeys.push(effect.idempotencyKey);
      return { sent: true };
    },
    { repeatable: true },
  );

  const keyInvalidErr = await failure(run.effect("a".repeat(256), async () => ({ ok: true })));
  const keyReusedErr = await failure(run.effect("dup-1", async () => ({ ok: true })));
  const outputInvalidErr = await failure(run.effect("big-1", async () => ({ data: "too-large" })));

  const cancelErr = new CallCancelledError("cancelled by caller");
  const cancelledErr = await failure(
    run.effect("cancel-1", async () => {
      throw cancelErr;
    }),
  );

  await run.finish();
  await collie.close();

  return {
    firstResult,
    firstEffectKey,
    firstIdempotencyKey,
    journalResult,
    journalBodyRuns,
    uncertainFromClose,
    uncertainOnNextOpen,
    reconciledResult,
    reconciledBodyRuns,
    repeatableFirstErr,
    repeatableSecondResult,
    repeatableKeys,
    keyInvalidErr,
    keyReusedErr,
    outputInvalidErr,
    cancelledErr,
    warned,
  };
}

async function verify(played: Played, clientCase: ClientCaseRecord): Promise<void> {
  await clientCase.check(
    "first declaration runs body once with key and idempotencyKey; restart returns journal without running body",
    () => {
      expect(played.firstEffectKey).toBe("order-1");
      expect(played.firstIdempotencyKey).toBe("idem-order-1");
      expect(played.firstResult).toMatchObject({
        source: "performed",
        output: { order_id: "ord-42" },
      });
      expect(played.firstResult).toHaveProperty("performedAt", expect.any(Date));
      expect(played.journalBodyRuns).toBe(0);
      expect(played.journalResult).toMatchObject({
        source: "journal",
        output: { order_id: "ord-42" },
      });
      expect(played.journalResult).toHaveProperty("performedAt", expect.any(Date));
    },
  );
  await clientCase.check(
    "body that failed after send raises non-retryable effect_uncertain until reconciled",
    () => {
      expect(played.uncertainFromClose).toBeInstanceOf(EffectUncertainError);
      expect(played.uncertainFromClose).toBeInstanceOf(PageError);
      expect(played.uncertainFromClose).toMatchObject({
        code: "effect_uncertain",
        group: "page",
        retryable: false,
      });
      expect(played.uncertainOnNextOpen).toBeInstanceOf(EffectUncertainError);
      expect(played.reconciledBodyRuns).toBe(0);
      expect(played.reconciledResult).toMatchObject({
        source: "reconciled",
        reconciledBy: "alice",
      });
      expect(played.reconciledResult).toHaveProperty("reconciledAt", expect.any(Date));
    },
  );
  await clientCase.check(
    "repeatable propagates original error and re-runs with the same idempotencyKey",
    () => {
      expect(played.repeatableFirstErr).toBeInstanceOf(Error);
      expect(played.repeatableFirstErr).not.toBeInstanceOf(EffectUncertainError);
      expect(played.repeatableKeys).toEqual(["idem-notify-1", "idem-notify-1"]);
      expect(played.repeatableSecondResult.source).toBe("performed");
    },
  );
  await clientCase.check(
    "key over 255 chars, reused key, and oversized output raise named ProgramError codes",
    () => {
      expect(played.keyInvalidErr).toBeInstanceOf(EffectKeyInvalidError);
      expect(played.keyInvalidErr).toBeInstanceOf(ProgramError);
      expect(played.keyReusedErr).toBeInstanceOf(EffectKeyReusedError);
      expect(played.keyReusedErr).toBeInstanceOf(ProgramError);
      expect(played.outputInvalidErr).toBeInstanceOf(EffectOutputInvalidError);
      expect(played.outputInvalidErr).toBeInstanceOf(ProgramError);
    },
  );
  await clientCase.check(
    "cancelled body sends cut_short and propagates original error unchanged",
    () => {
      expect(played.cancelledErr).toBeInstanceOf(CallCancelledError);
      expect(played.cancelledErr).not.toBeInstanceOf(EffectUncertainError);
    },
  );
  await clientCase.check(
    "scripted engine saw the exact expected effect.open and effect.close sequence",
    () => {
      expect(played.warned).toEqual([]);
    },
  );
}

describe("Declared Effects (run.effect)", { tags: ["hermetic"] }, () => {
  test(
    "run once, replay from journal, handle uncertain/reconciled, repeatable, errors and cancellation (attached)",
    { tags: ["client_case/effects-declared-and-journalled", "attached", ...COVERS_TAGS] },
    async ({ testEnv, clientCase }) => {
      const env = scriptedEngineEnv(testEnv, "collie", "run/effects.json");
      const result = await play((logger) =>
        // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
        Collie.connect({ env, logger }),
      );
      await verify(result, clientCase);
    },
  );

  test(
    "run once, replay from journal, handle uncertain/reconciled, repeatable, errors and cancellation (daemon)",
    { tags: ["client_case/effects-declared-and-journalled", "daemon", ...COVERS_TAGS] },
    async ({ testEnv, processes, clientCase }) => {
      const daemon = await startScriptedDaemon(
        testEnv,
        processes,
        "run/effects-from-a-daemon.json",
        "socket",
      );
      const result = await play((logger) =>
        // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
        Collie.connect({ engine: "daemon", env: testEnv.env, logger }),
      );
      const exit = await daemon.exit;
      await verify(result, clientCase);
      await clientCase.check("the Daemon played its script through", () =>
        expect(exit).toMatchObject({ code: 0 }),
      );
    },
  );
});

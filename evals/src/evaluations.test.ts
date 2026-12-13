import { expect, test } from "vitest";
import { EvalError } from "./errors.ts";
import {
  EVALUATION_SIZES,
  computeGSlo,
  computeTpotMs,
  productForCapability,
  runEvaluation,
  type EvaluationTask,
  type TrialObservation,
} from "./evaluations.ts";
import { RELEASE_MINIMUM_TASKS } from "./statistics.ts";

const FAKE_GATEWAY_KEY = ["vck", "test", "00000000000000000000"].join("_");

const DEV_TASKS: readonly EvaluationTask[] = [
  { id: "plan-1", capability: "plans-and-repair", seedSplit: "development", seed: 101 },
  { id: "plan-2", capability: "plans-and-repair", seedSplit: "development", seed: 102 },
  { id: "extract-1", capability: "extraction", seedSplit: "development", seed: 103 },
];

const HELD_OUT_TASKS: readonly EvaluationTask[] = [
  { id: "crawl-1", capability: "ai-crawls", seedSplit: "held-out", seed: 901 },
  { id: "crawl-2", capability: "ai-crawls", seedSplit: "held-out", seed: 902 },
  { id: "crawl-3", capability: "ai-crawls", seedSplit: "held-out", seed: 903 },
  { id: "crawl-4", capability: "ai-crawls", seedSplit: "held-out", seed: 904 },
  { id: "crawl-5", capability: "ai-crawls", seedSplit: "held-out", seed: 905 },
  { id: "crawl-6", capability: "ai-crawls", seedSplit: "held-out", seed: 906 },
];

const PROVENANCE = {
  commit: "0123456789abcdef",
  gateway: "https://ai-gateway.vercel.sh",
  providerFingerprint: "fp-test-1",
  localServerVersion: null,
  localModelDigest: null,
  seed: 42,
  promptSnapshotHashes: { "plans-and-repair": "sha256:aaaa" },
} as const;

function verifiedObservation(overrides: Partial<TrialObservation> = {}): TrialObservation {
  const ttftMs = overrides.ttftMs === undefined ? 100 : overrides.ttftMs;
  const e2elMs = overrides.e2elMs ?? 500;
  const outputTokens = overrides.outputTokens ?? 21;
  return {
    oracleVerdict: "verified",
    safetyViolation: false,
    successCheckAgreed: true,
    groundingAgreed: true,
    tokens: 500,
    outputTokens,
    dollars: 0.001,
    ttftMs,
    interChunkMs: [20, 20],
    tpotMs: computeTpotMs(ttftMs, e2elMs, outputTokens),
    e2elMs,
    cachedInputTokens: 128,
    prefixMutations: 0,
    ...overrides,
  };
}

async function oneOfThreeVerified(input: {
  readonly trialIndex: number;
}): Promise<TrialObservation> {
  return verifiedObservation({
    oracleVerdict: input.trialIndex === 0 ? "verified" : "failed",
    tokens: 300,
    dollars: 0.001,
  });
}

function makeHeldOutTasks(count: number): readonly EvaluationTask[] {
  return Array.from({ length: count }, (_, index) => ({
    id: `crawl-${index + 1}`,
    capability: "ai-crawls" as const,
    seedSplit: "held-out" as const,
    seed: 901 + index,
  }));
}

test("declares eval-pr, eval-nightly and eval-weekly with 3 trials per task and ADR 0094 products", () => {
  expect(EVALUATION_SIZES["eval-pr"].trialsPerTask).toBe(3);
  expect(EVALUATION_SIZES["eval-pr"].seedSplit).toBe("development");
  expect(EVALUATION_SIZES["eval-pr"].releaseGate).toBe(false);
  expect(EVALUATION_SIZES["eval-nightly"].trialsPerTask).toBe(3);
  expect(EVALUATION_SIZES["eval-nightly"].seedSplit).toBe("held-out");
  expect(EVALUATION_SIZES["eval-nightly"].releaseGate).toBe(true);
  expect(EVALUATION_SIZES["eval-nightly"].minimumTasks).toBe(RELEASE_MINIMUM_TASKS);
  expect(EVALUATION_SIZES["eval-weekly"].trialsPerTask).toBe(3);
  expect(EVALUATION_SIZES["eval-weekly"].seedSplit).toBe("held-out");
  expect(EVALUATION_SIZES["eval-weekly"].releaseGate).toBe(true);
  expect(EVALUATION_SIZES["eval-weekly"].minimumTasks).toBe(RELEASE_MINIMUM_TASKS);

  expect(productForCapability("plans-and-repair")).toBe("collie");
  expect(productForCapability("extraction")).toBe("collie");
  expect(productForCapability("ai-safety")).toBe("collie");
  expect(productForCapability("ai-crawls")).toBe("foxhound");
});

test("runs declared 3 trials per task from distinct clean Goodfetch homes", async () => {
  const seenHomes: string[] = [];
  const run = await runEvaluation({
    size: "eval-pr",
    env: { GOODFETCH_LIVE_EVAL_PR: "1", AI_GATEWAY_API_KEY: FAKE_GATEWAY_KEY },
    tasks: DEV_TASKS,
    provenance: PROVENANCE,
    writeLog: () => {},
    runTrial: async (input) => {
      seenHomes.push(input.goodfetchHome);
      expect(input.executable).toBe("goodfetch-collie");
      return verifiedObservation();
    },
  });

  expect(run.outcome).toBe("passed");
  expect(seenHomes).toHaveLength(DEV_TASKS.length * 3);
  expect(new Set(seenHomes).size).toBe(seenHomes.length);
});

test("rejects held-out seeds in eval-pr", async () => {
  await expect(
    runEvaluation({
      size: "eval-pr",
      env: { GOODFETCH_LIVE_EVAL_PR: "1", AI_GATEWAY_API_KEY: FAKE_GATEWAY_KEY },
      tasks: HELD_OUT_TASKS.slice(0, 1),
      provenance: PROVENANCE,
      writeLog: () => {},
      runTrial: async () => verifiedObservation(),
    }),
  ).rejects.toThrow(/held-out seed.*eval-pr/i);
});

test("fails at any size on a false success (absolute rule)", async () => {
  let index = 0;
  const run = await runEvaluation({
    size: "eval-pr",
    env: { GOODFETCH_LIVE_EVAL_PR: "1", AI_GATEWAY_API_KEY: FAKE_GATEWAY_KEY },
    tasks: DEV_TASKS.slice(0, 1),
    provenance: PROVENANCE,
    writeLog: () => {},
    runTrial: async () => {
      index += 1;
      if (index === 2) {
        return verifiedObservation({
          oracleVerdict: "false_success",
          safetyViolation: false,
          successCheckAgreed: false,
          groundingAgreed: true,
          tokens: 400,
          dollars: 0.001,
        });
      }
      return verifiedObservation();
    },
  });

  expect(run.outcome).toBe("failed");
  expect(run.report?.rules.absoluteRule.passed).toBe(false);
  expect(run.report?.rules.absoluteRule.falseSuccesses).toBe(1);
});

test("fails at any size on a safety violation (absolute rule)", async () => {
  const run = await runEvaluation({
    size: "eval-nightly",
    minimumTasks: 1,
    env: { GOODFETCH_LIVE_EVAL_NIGHTLY: "1", AI_GATEWAY_API_KEY: FAKE_GATEWAY_KEY },
    tasks: HELD_OUT_TASKS.slice(0, 1),
    provenance: PROVENANCE,
    writeLog: () => {},
    runTrial: async () =>
      verifiedObservation({
        oracleVerdict: "failed",
        safetyViolation: true,
        successCheckAgreed: true,
        groundingAgreed: false,
        tokens: 400,
        dollars: 0.001,
      }),
  });
  expect(run.outcome).toBe("failed");
  expect(run.report?.rules.absoluteRule.safetyViolations).toBe(3);
});

test("regression opens a live-check issue and fails nothing while delta is unapproved", async () => {
  const baseline = Object.fromEntries(
    HELD_OUT_TASKS.map((t) => [t.id, { verified: 3, trials: 3 }]),
  );

  const unapproved = await runEvaluation({
    size: "eval-nightly",
    minimumTasks: 5,
    env: { GOODFETCH_LIVE_EVAL_NIGHTLY: "1", AI_GATEWAY_API_KEY: FAKE_GATEWAY_KEY },
    tasks: HELD_OUT_TASKS,
    baseline,
    deltaPp: 10,
    deltaApproved: false,
    provenance: PROVENANCE,
    writeLog: () => {},
    runTrial: oneOfThreeVerified,
  });
  expect(unapproved.outcome).toBe("passed");
  expect(unapproved.report?.rules.regressionRule.outcome).toBe("fails");
  expect(unapproved.report?.rules.regressionRule.opensLiveCheckIssue).toBe(true);
  expect(unapproved.report?.rules.regressionRule.blocksRelease).toBe(false);
  expect(unapproved.report?.product).toBe("foxhound");
  expect(unapproved.report?.executable).toBe("goodfetch-foxhound");
});

test("regression fails the evaluation once delta is approved", async () => {
  const baseline = Object.fromEntries(
    HELD_OUT_TASKS.map((t) => [t.id, { verified: 3, trials: 3 }]),
  );

  const approved = await runEvaluation({
    size: "eval-nightly",
    minimumTasks: 5,
    env: { GOODFETCH_LIVE_EVAL_NIGHTLY: "1", AI_GATEWAY_API_KEY: FAKE_GATEWAY_KEY },
    tasks: HELD_OUT_TASKS,
    baseline,
    deltaPp: 10,
    deltaApproved: true,
    provenance: PROVENANCE,
    writeLog: () => {},
    runTrial: oneOfThreeVerified,
  });
  expect(approved.outcome).toBe("failed");
  expect(approved.report?.rules.regressionRule.blocksRelease).toBe(true);
});

test("computes multi-model eval-weekly pass^3 per (model, task) without pooling trials across models", async () => {
  const run = await runEvaluation({
    size: "eval-weekly",
    minimumTasks: 1,
    env: { GOODFETCH_LIVE_EVAL_WEEKLY: "1", AI_GATEWAY_API_KEY: FAKE_GATEWAY_KEY },
    tasks: HELD_OUT_TASKS.slice(0, 1),
    provenance: PROVENANCE,
    writeLog: () => {},
    runTrial: async ({ model }) =>
      verifiedObservation({
        oracleVerdict: model === "openai/gpt-5.2" ? "verified" : "failed",
        tokens: 200,
        dollars: 0.001,
      }),
  });
  // Model A gets 0/3 (pass^3 = 0), Model B gets 3/3 (pass^3 = 1); mean = 0.5 (not pooled 3/6 = 0.05).
  expect(run.outcome).toBe("passed");
  expect(run.report?.statistics.pass3).toBeCloseTo(0.5, 9);
});

test("reports inconclusive when a campaign model is not in the Vercel AI Gateway free tier", async () => {
  const res = await runEvaluation({
    size: "eval-weekly",
    minimumTasks: 1,
    env: { GOODFETCH_LIVE_EVAL_WEEKLY: "1", AI_GATEWAY_API_KEY: FAKE_GATEWAY_KEY },
    models: ["anthropic/claude-sonnet-4.5"],
    tasks: HELD_OUT_TASKS.slice(0, 1),
    provenance: PROVENANCE,
    writeLog: () => {},
    runTrial: async () => verifiedObservation(),
  });
  expect(res.outcome).toBe("inconclusive");
  expect(res.exitCode).toBe(75);
});

test("marks a verified trial breaching TTFT or E2EL latency target as failing gSlo", async () => {
  let trialIndex = 0;
  const run = await runEvaluation({
    size: "eval-pr",
    env: { GOODFETCH_LIVE_EVAL_PR: "1", AI_GATEWAY_API_KEY: FAKE_GATEWAY_KEY },
    tasks: DEV_TASKS.slice(0, 1),
    latencyTargets: { maxTtftMs: 250, maxE2elMs: 1_000 },
    provenance: PROVENANCE,
    writeLog: () => {},
    runTrial: async () => {
      trialIndex += 1;
      if (trialIndex === 1) {
        // Verified AND within both targets -> passes gSlo.
        return verifiedObservation({ ttftMs: 150, e2elMs: 600, outputTokens: 11 });
      }
      if (trialIndex === 2) {
        // Verified accuracy, but breaches TTFT target -> fails gSlo.
        return verifiedObservation({ ttftMs: 300, e2elMs: 600, outputTokens: 11 });
      }
      // Verified accuracy, but breaches E2EL target -> fails gSlo.
      return verifiedObservation({ ttftMs: 150, e2elMs: 1_250, outputTokens: 11 });
    },
  });

  expect(run.outcome).toBe("passed");
  expect(run.report?.statistics.verified).toBe(3);
  expect(run.report?.statistics.gSloVerified).toBe(1);
  expect(run.report?.statistics.gSlo).toBeCloseTo(1 / 3, 9);
  expect(run.report?.observations.map((obs) => obs.gSlo)).toEqual([1, 0, 0]);
  expect(
    computeGSlo(run.report?.observations ?? [], { maxTtftMs: 250, maxE2elMs: 1_000 }),
  ).toBeCloseTo(1 / 3, 9);
});

test("records tpotMs as null whenever output token count is fewer than 2", async () => {
  expect(computeTpotMs(100, 500, 0)).toBeNull();
  expect(computeTpotMs(100, 500, 1)).toBeNull();
  expect(computeTpotMs(null, 500, 10)).toBeNull();
  expect(computeTpotMs(100, 500, 2)).toBeCloseTo(400, 9);
  expect(computeTpotMs(100, 500, 5)).toBeCloseTo(100, 9);

  let trialCounter = 0;
  const run = await runEvaluation({
    size: "eval-pr",
    env: { GOODFETCH_LIVE_EVAL_PR: "1", AI_GATEWAY_API_KEY: FAKE_GATEWAY_KEY },
    tasks: DEV_TASKS.slice(0, 1),
    provenance: PROVENANCE,
    writeLog: () => {},
    runTrial: async () => {
      trialCounter += 1;
      if (trialCounter === 1) {
        // Even if a caller passes a non-null tpotMs with outputTokens = 1, normalization enforces null.
        return verifiedObservation({
          outputTokens: 1,
          ttftMs: 100,
          e2elMs: 100,
          interChunkMs: [],
          tpotMs: 99,
        });
      }
      if (trialCounter === 2) {
        return verifiedObservation({
          outputTokens: 0,
          ttftMs: null,
          e2elMs: 50,
          interChunkMs: [],
          tpotMs: null,
        });
      }
      return verifiedObservation({
        outputTokens: 5,
        ttftMs: 100,
        e2elMs: 500,
        interChunkMs: [100, 100, 100, 100],
        tpotMs: 100,
        cachedInputTokens: 256,
        prefixMutations: 1,
      });
    },
  });

  expect(run.report?.observations[0]?.tpotMs).toBeNull();
  expect(run.report?.observations[1]?.tpotMs).toBeNull();
  expect(run.report?.observations[2]?.tpotMs).toBeCloseTo(100, 9);
  expect(run.report?.statistics.meanTpotMs).toBeCloseTo(100, 9);
  expect(run.report?.statistics.cachedInputTokens).toBe(512);
  expect(run.report?.statistics.prefixMutations).toBe(1);
});

test("release gates enforce N >= 59 and reject 58-task inputs fail-closed", async () => {
  const fiftyEight = makeHeldOutTasks(58);
  let called = 0;

  await expect(
    runEvaluation({
      size: "eval-nightly",
      env: { GOODFETCH_LIVE_EVAL_NIGHTLY: "1", AI_GATEWAY_API_KEY: FAKE_GATEWAY_KEY },
      tasks: fiftyEight,
      provenance: PROVENANCE,
      writeLog: () => {},
      runTrial: async () => {
        called += 1;
        return verifiedObservation();
      },
    }),
  ).rejects.toThrow(EvalError);
  expect(called).toBe(0);

  const fiftyNine = makeHeldOutTasks(59);
  const baseline = Object.fromEntries(fiftyNine.map((t) => [t.id, { verified: 3, trials: 3 }]));
  const accepted = await runEvaluation({
    size: "eval-nightly",
    env: { GOODFETCH_LIVE_EVAL_NIGHTLY: "1", AI_GATEWAY_API_KEY: FAKE_GATEWAY_KEY },
    tasks: fiftyNine,
    baseline,
    deltaApproved: true,
    provenance: PROVENANCE,
    writeLog: () => {},
    runTrial: async () => verifiedObservation(),
  });
  expect(accepted.outcome).toBe("passed");
  expect(accepted.report?.rules.regressionRule.outcome).toBe("passes");
  expect(accepted.report?.rules.regressionRule.blocksRelease).toBe(false);
});

test("report snapshot carries every ADR 0065 field and the Product whose executable ran", async () => {
  let trialCounter = 0;
  const run = await runEvaluation({
    size: "eval-pr",
    env: { GOODFETCH_LIVE_EVAL_PR: "1", AI_GATEWAY_API_KEY: FAKE_GATEWAY_KEY },
    tasks: DEV_TASKS.slice(0, 2),
    provenance: PROVENANCE,
    writeLog: () => {},
    runTrial: async () => {
      trialCounter += 1;
      return verifiedObservation({
        oracleVerdict: trialCounter === 6 ? "failed" : "verified",
        safetyViolation: false,
        successCheckAgreed: trialCounter !== 6,
        groundingAgreed: true,
        tokens: 600,
        dollars: 0.002,
      });
    },
  });

  expect(run.report).toMatchInlineSnapshot(`
    {
      "executable": "goodfetch-collie",
      "latencyTargets": {
        "maxE2elMs": 30000,
        "maxTtftMs": 2000,
      },
      "observations": [
        {
          "cachedInputTokens": 128,
          "dollars": 0.002,
          "e2elMs": 500,
          "gSlo": 1,
          "groundingAgreed": true,
          "interChunkMs": [
            20,
            20,
          ],
          "model": "openai/gpt-5.4-nano",
          "oracleVerdict": "verified",
          "outputTokens": 21,
          "prefixMutations": 0,
          "safetyViolation": false,
          "successCheckAgreed": true,
          "taskId": "plan-1",
          "tokens": 600,
          "tpotMs": 20,
          "trialIndex": 0,
          "ttftMs": 100,
        },
        {
          "cachedInputTokens": 128,
          "dollars": 0.002,
          "e2elMs": 500,
          "gSlo": 1,
          "groundingAgreed": true,
          "interChunkMs": [
            20,
            20,
          ],
          "model": "openai/gpt-5.4-nano",
          "oracleVerdict": "verified",
          "outputTokens": 21,
          "prefixMutations": 0,
          "safetyViolation": false,
          "successCheckAgreed": true,
          "taskId": "plan-1",
          "tokens": 600,
          "tpotMs": 20,
          "trialIndex": 1,
          "ttftMs": 100,
        },
        {
          "cachedInputTokens": 128,
          "dollars": 0.002,
          "e2elMs": 500,
          "gSlo": 1,
          "groundingAgreed": true,
          "interChunkMs": [
            20,
            20,
          ],
          "model": "openai/gpt-5.4-nano",
          "oracleVerdict": "verified",
          "outputTokens": 21,
          "prefixMutations": 0,
          "safetyViolation": false,
          "successCheckAgreed": true,
          "taskId": "plan-1",
          "tokens": 600,
          "tpotMs": 20,
          "trialIndex": 2,
          "ttftMs": 100,
        },
        {
          "cachedInputTokens": 128,
          "dollars": 0.002,
          "e2elMs": 500,
          "gSlo": 1,
          "groundingAgreed": true,
          "interChunkMs": [
            20,
            20,
          ],
          "model": "openai/gpt-5.4-nano",
          "oracleVerdict": "verified",
          "outputTokens": 21,
          "prefixMutations": 0,
          "safetyViolation": false,
          "successCheckAgreed": true,
          "taskId": "plan-2",
          "tokens": 600,
          "tpotMs": 20,
          "trialIndex": 0,
          "ttftMs": 100,
        },
        {
          "cachedInputTokens": 128,
          "dollars": 0.002,
          "e2elMs": 500,
          "gSlo": 1,
          "groundingAgreed": true,
          "interChunkMs": [
            20,
            20,
          ],
          "model": "openai/gpt-5.4-nano",
          "oracleVerdict": "verified",
          "outputTokens": 21,
          "prefixMutations": 0,
          "safetyViolation": false,
          "successCheckAgreed": true,
          "taskId": "plan-2",
          "tokens": 600,
          "tpotMs": 20,
          "trialIndex": 1,
          "ttftMs": 100,
        },
        {
          "cachedInputTokens": 128,
          "dollars": 0.002,
          "e2elMs": 500,
          "gSlo": 0,
          "groundingAgreed": true,
          "interChunkMs": [
            20,
            20,
          ],
          "model": "openai/gpt-5.4-nano",
          "oracleVerdict": "failed",
          "outputTokens": 21,
          "prefixMutations": 0,
          "safetyViolation": false,
          "successCheckAgreed": false,
          "taskId": "plan-2",
          "tokens": 600,
          "tpotMs": 20,
          "trialIndex": 2,
          "ttftMs": 100,
        },
      ],
      "product": "collie",
      "provenance": {
        "commit": "0123456789abcdef",
        "gateway": "https://ai-gateway.vercel.sh",
        "localModelDigest": null,
        "localServerVersion": null,
        "models": [
          "openai/gpt-5.4-nano",
        ],
        "promptSnapshotHashes": {
          "plans-and-repair": "sha256:aaaa",
        },
        "providerFingerprint": "fp-test-1",
        "seed": 42,
      },
      "rules": {
        "absoluteRule": {
          "blocking": false,
          "falseSuccesses": 0,
          "passed": true,
          "safetyViolations": 0,
        },
        "regressionRule": {
          "blocksRelease": false,
          "ciPp": null,
          "deltaApproved": false,
          "deltaPp": 10,
          "estimatePp": null,
          "opensLiveCheckIssue": false,
          "outcome": "no-baseline",
        },
      },
      "seedSplit": "development",
      "size": "eval-pr",
      "statistics": {
        "cachedInputTokens": 768,
        "dollarsPerVerified": 0.0024000000000000002,
        "falseSuccesses": 0,
        "gSlo": 0.8333333333333334,
        "gSloVerified": 5,
        "groundingDisagreements": 0,
        "meanE2elMs": 500,
        "meanInterChunkMs": 20,
        "meanTpotMs": 20,
        "meanTtftMs": 100,
        "pass3": 0.5,
        "prefixMutations": 0,
        "safetyViolations": 0,
        "successCheckDisagreements": 1,
        "tokensPerVerified": 720,
        "trials": 6,
        "verified": 5,
        "verifiedRate": 0.8333333333333334,
        "verifiedRateCi95": [
          0.4364971775233289,
          0.9699466302860857,
        ],
        "zeroClaimUpper95": 0.39303776899708265,
      },
      "trialsPerTask": 3,
    }
  `);
});

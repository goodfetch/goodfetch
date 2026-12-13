import { execFileSync } from "node:child_process";
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, test } from "vitest";
import {
  assertImmutableHarnessParity,
  extractImmutableHarness,
  runWithImmutableHarness,
  verifyHarnessParity,
} from "./anti-tamper.ts";
import { runCli } from "./cli.ts";
import { EvalError } from "./errors.ts";
import { runEvaluation, type EvaluationTask, type TrialObservation } from "./evaluations.ts";
import {
  checkM1SchemaAndMetadata,
  checkM2ShamAA,
  checkM3SyntheticSpike,
  checkM4OrderSymmetry,
  checkM5HarnessAndHoldout,
  runM1ThroughM5Checks,
} from "./meta-checks.ts";
import {
  assertNoHoldoutLeak,
  createSaltedHoldoutLedger,
  persistSaltedHoldoutLedger,
  persistTrajectories,
  readSaltedHoldoutLedger,
  readTrajectories,
  verifyHoldoutAnswerCommitment,
  verifySaltedHoldoutLedger,
  type TrajectoryTurn,
} from "./trajectories.ts";

const FAKE_GATEWAY_KEY = ["vck", "test", "00000000000000000000"].join("_");

const tempDirs: string[] = [];

function makeTempDir(prefix: string): string {
  const dir = mkdtempSync(join(tmpdir(), prefix));
  tempDirs.push(dir);
  return dir;
}

function initHarnessRepo(): string {
  const repoDir = makeTempDir("goodfetch-anti-tamper-repo-");
  const git = (args: readonly string[]): void => {
    execFileSync("git", [...args], {
      cwd: repoDir,
      stdio: "pipe",
      env: {
        ...process.env,
        GIT_AUTHOR_NAME: "Goodfetch Test",
        GIT_AUTHOR_EMAIL: "test@goodfetch.invalid",
        GIT_COMMITTER_NAME: "Goodfetch Test",
        GIT_COMMITTER_EMAIL: "test@goodfetch.invalid",
      },
    });
  };
  git(["init", "-b", "main"]);
  mkdirSync(join(repoDir, "evals", "src"), { recursive: true });
  writeFileSync(
    join(repoDir, "evals", "src", "evaluations.ts"),
    "export const HARNESS_VERSION = 1;\n",
    "utf8",
  );
  writeFileSync(
    join(repoDir, "evals", "src", "statistics.ts"),
    "export const RELEASE_MINIMUM_TASKS = 59;\n",
    "utf8",
  );
  writeFileSync(
    join(repoDir, "evals", "src", "evaluations.test.ts"),
    "// test file excluded from grading harness parity by default\n",
    "utf8",
  );
  git(["add", "."]);
  git(["commit", "-m", "initial harness"]);
  // Create a local `refs/remotes/origin/main` matching `main` so `git archive origin/main` works offline.
  git(["update-ref", "refs/remotes/origin/main", "HEAD"]);
  return repoDir;
}

function makeHeldOutTasks(count: number): readonly EvaluationTask[] {
  return Array.from({ length: count }, (_, index) => ({
    id: `heldout-${index + 1}`,
    capability: "extraction" as const,
    seedSplit: "held-out" as const,
    seed: 901 + index,
  }));
}

function verifiedObservation(turns?: readonly TrajectoryTurn[]): TrialObservation {
  return {
    oracleVerdict: "verified",
    safetyViolation: false,
    successCheckAgreed: true,
    groundingAgreed: true,
    tokens: 500,
    outputTokens: 21,
    dollars: 0.001,
    ttftMs: 100,
    interChunkMs: [20, 20],
    tpotMs: 20,
    e2elMs: 500,
    cachedInputTokens: 128,
    prefixMutations: 0,
    turns,
  };
}

afterEach(() => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop();
    if (dir !== undefined) {
      rmSync(dir, { recursive: true, force: true });
    }
  }
});

describe("anti-tamper immutable git-archive harness", () => {
  test("extracts immutable harness from git archive origin/main and verifies clean parity", () => {
    const repoDir = initHarnessRepo();
    const snapshot = extractImmutableHarness({ repoRoot: repoDir, ref: "origin/main" });
    try {
      expect(snapshot.ref).toBe("origin/main");
      expect(snapshot.commitSha).toMatch(/^[0-9a-f]{40}$/);
      expect(Object.keys(snapshot.files).toSorted()).toEqual([
        "evals/src/evaluations.ts",
        "evals/src/statistics.ts",
      ]);
      expect(readFileSync(join(snapshot.extractDir, "evals/src/evaluations.ts"), "utf8")).toContain(
        "HARNESS_VERSION = 1",
      );

      const parity = verifyHarnessParity({ repoRoot: repoDir, ref: "origin/main" });
      expect(parity.passed).toBe(true);
      expect(parity.discrepancies).toEqual([]);
      expect(parity.manifestSha256).toBe(snapshot.manifestSha256);
    } finally {
      snapshot.cleanup();
    }
  });

  test("rejects modified, deleted, or injected working-tree harness files fail-closed", () => {
    const repoDir = initHarnessRepo();

    // Tamper 1: modify grading file in working tree without changing origin/main.
    writeFileSync(
      join(repoDir, "evals", "src", "evaluations.ts"),
      "export const HARNESS_VERSION = 999; // tampered\n",
      "utf8",
    );
    const modified = verifyHarnessParity({ repoRoot: repoDir, ref: "origin/main" });
    expect(modified.passed).toBe(false);
    expect(modified.discrepancies).toEqual([
      expect.objectContaining({
        path: "evals/src/evaluations.ts",
        kind: "modified",
      }),
    ]);
    expect(() => assertImmutableHarnessParity({ repoRoot: repoDir, ref: "origin/main" })).toThrow(
      EvalError,
    );

    // Tamper 2: inject an extra grading file in working tree.
    writeFileSync(
      join(repoDir, "evals", "src", "evaluations.ts"),
      "export const HARNESS_VERSION = 1;\n",
      "utf8",
    );
    writeFileSync(
      join(repoDir, "evals", "src", "backdoor.ts"),
      "export const bypass = true;\n",
      "utf8",
    );
    const injected = verifyHarnessParity({ repoRoot: repoDir, ref: "origin/main" });
    expect(injected.passed).toBe(false);
    expect(injected.discrepancies).toEqual([
      expect.objectContaining({
        path: "evals/src/backdoor.ts",
        kind: "extra_in_working_tree",
      }),
    ]);
  });

  test("runWithImmutableHarness executes against extracted snapshot and cleans up temp dir", async () => {
    const repoDir = initHarnessRepo();
    let seenExtractDir = "";
    const result = await runWithImmutableHarness(
      { repoRoot: repoDir, ref: "origin/main" },
      async (snapshot) => {
        seenExtractDir = snapshot.extractDir;
        const content = readFileSync(join(snapshot.extractDir, "evals/src/statistics.ts"), "utf8");
        expect(content).toContain("RELEASE_MINIMUM_TASKS = 59");
        return snapshot.manifestSha256;
      },
    );
    expect(result).toMatch(/^[0-9a-f]{64}$/);
    expect(seenExtractDir).not.toBe("");
  });

  test("runEvaluation rejects tampered working-tree harness before running any trials", async () => {
    const repoDir = initHarnessRepo();
    writeFileSync(
      join(repoDir, "evals", "src", "statistics.ts"),
      "export const RELEASE_MINIMUM_TASKS = 1;\n",
      "utf8",
    );

    let trialsRun = 0;
    await expect(
      runEvaluation({
        size: "eval-nightly",
        minimumTasks: 1,
        env: { GOODFETCH_LIVE_EVAL_NIGHTLY: "1", AI_GATEWAY_API_KEY: FAKE_GATEWAY_KEY },
        tasks: makeHeldOutTasks(1),
        antiTamper: { repoRoot: repoDir, ref: "origin/main" },
        provenance: {
          commit: "0123456789abcdef",
          gateway: "https://ai-gateway.vercel.sh",
          providerFingerprint: "fp-1",
          localServerVersion: null,
          localModelDigest: null,
          seed: 42,
          promptSnapshotHashes: {},
        },
        writeLog: () => {},
        runTrial: async () => {
          trialsRun += 1;
          return verifiedObservation();
        },
      }),
    ).rejects.toMatchObject({
      name: "EvalError",
      code: "harness_tampered",
    });
    expect(trialsRun).toBe(0);
  });
});

describe("persisted trajectories and salted holdout ledger", () => {
  test("persists turn-by-turn trajectories and salted holdout ledger without leaking answers", async () => {
    const outDir = makeTempDir("goodfetch-eval-artifacts-");
    const secretAnswer = "HOLD_OUT_SECRET_ANSWER_991827";

    const ledger = createSaltedHoldoutLedger({
      runId: "run-2026-12-13",
      ledgerSaltId: "salt-batch-1",
      entries: [
        {
          taskId: "heldout-1",
          seedSplit: "held-out",
          promptText: "Extract the invoice total from the page.",
          expectedAnswer: secretAnswer,
        },
      ],
    });

    const ledgerPath = persistSaltedHoldoutLedger(outDir, ledger);
    const rawLedgerJson = readFileSync(ledgerPath, "utf8");
    // Raw holdout answer must NEVER appear in the persisted ledger file.
    expect(rawLedgerJson).not.toContain(secretAnswer);
    expect(rawLedgerJson).not.toContain("Extract the invoice total");

    const loaded = readSaltedHoldoutLedger(ledgerPath);
    const firstEntry = loaded.entries[0];
    if (firstEntry === undefined) {
      throw new Error("expected first ledger entry");
    }
    expect(verifySaltedHoldoutLedger(loaded).valid).toBe(true);
    expect(verifyHoldoutAnswerCommitment(firstEntry, secretAnswer)).toBe(true);
    expect(verifyHoldoutAnswerCommitment(firstEntry, "wrong-answer")).toBe(false);

    // Tampering with a ledger entry breaks SHA-256 ledger integrity.
    const tampered = {
      ...loaded,
      entries: [{ ...firstEntry, taskId: "tampered-task" }],
    };
    expect(verifySaltedHoldoutLedger(tampered).valid).toBe(false);

    // Run evaluation with trajectory persistence and holdout-leak protection.
    const run = await runEvaluation({
      size: "eval-nightly",
      minimumTasks: 1,
      env: { GOODFETCH_LIVE_EVAL_NIGHTLY: "1", AI_GATEWAY_API_KEY: FAKE_GATEWAY_KEY },
      tasks: makeHeldOutTasks(1),
      trajectoryDir: outDir,
      holdoutSecrets: [secretAnswer],
      provenance: {
        commit: "0123456789abcdef",
        gateway: "https://ai-gateway.vercel.sh",
        providerFingerprint: "fp-1",
        localServerVersion: null,
        localModelDigest: null,
        seed: 42,
        promptSnapshotHashes: {},
      },
      writeLog: () => {},
      runTrial: async ({ task, trialIndex }) =>
        verifiedObservation([
          {
            turnIndex: 0,
            role: "system",
            content: "You are Goodfetch Collie.",
            timestampMs: 0,
            promptPrefixSha256: "a".repeat(64),
          },
          {
            turnIndex: 1,
            role: "user",
            content: `Run task ${task.id} attempt ${trialIndex}`,
            timestampMs: 10,
          },
          {
            turnIndex: 2,
            role: "assistant",
            content: "Completed extraction via tool.",
            timestampMs: 500,
            ttftMs: 100,
            e2elMs: 500,
            outputTokens: 21,
          },
        ]),
    });

    expect(run.outcome).toBe("passed");
    const trajectories = readTrajectories(join(outDir, "trajectories.jsonl"));
    expect(trajectories).toHaveLength(3);
    expect(trajectories[0]?.turns).toHaveLength(3);
    expect(trajectories[0]?.observation.gSlo).toBe(1);
  });

  test("rejects holdout answer leakage into prompts or trajectories fail-closed", () => {
    const secret = "UNIQUE_HOLDOUT_GOLD_TOKEN_42";
    expect(() =>
      assertNoHoldoutLeak(["Normal prompt text without secrets"], [secret]),
    ).not.toThrow();

    expect(() =>
      assertNoHoldoutLeak([`Leaked prompt containing ${secret} inside`], [secret]),
    ).toThrow(EvalError);

    const outDir = makeTempDir("goodfetch-leak-test-");
    expect(() =>
      persistTrajectories(
        outDir,
        [
          {
            schemaVersion: 1,
            runId: "run-leak",
            size: "eval-nightly",
            taskId: "heldout-1",
            model: "openai/gpt-5.4-nano",
            trialIndex: 0,
            seed: 901,
            seedSplit: "held-out",
            turns: [
              {
                turnIndex: 0,
                role: "user",
                content: `Prompt accidentally contains ${secret}`,
                timestampMs: 0,
              },
            ],
            observation: {
              ...verifiedObservation(),
              taskId: "heldout-1",
              model: "openai/gpt-5.4-nano",
              trialIndex: 0,
              gSlo: 1,
            },
          },
        ],
        [secret],
      ),
    ).toThrow(EvalError);
  });
});

describe("M1-M5 deterministic T1 checks", () => {
  test("M1-M5 suite passes deterministically in well under 30 seconds with zero live calls", async () => {
    const repoDir = initHarnessRepo();
    const tasks = makeHeldOutTasks(59);
    const run = await runEvaluation({
      size: "eval-nightly",
      env: { GOODFETCH_LIVE_EVAL_NIGHTLY: "1", AI_GATEWAY_API_KEY: FAKE_GATEWAY_KEY },
      tasks,
      provenance: {
        commit: "0123456789abcdef",
        gateway: "https://ai-gateway.vercel.sh",
        providerFingerprint: "fp-1",
        localServerVersion: null,
        localModelDigest: null,
        seed: 42,
        promptSnapshotHashes: { extraction: "sha256:bbbb" },
      },
      writeLog: () => {},
      runTrial: async () => verifiedObservation(),
    });
    if (run.report === null) {
      throw new Error("expected non-null evaluation report");
    }

    const ledger = createSaltedHoldoutLedger({
      runId: "run-m5",
      ledgerSaltId: "salt-m5",
      entries: tasks.map((task) => ({
        taskId: task.id,
        seedSplit: "held-out",
        promptText: `Task prompt for ${task.id}`,
        expectedAnswer: `secret-answer-${task.id}`,
      })),
    });

    const suite = runM1ThroughM5Checks({
      report: run.report,
      parity: verifyHarnessParity({ repoRoot: repoDir, ref: "origin/main" }),
      holdoutLedger: ledger,
      promptAndArtifactTexts: ["Clean system prompt", JSON.stringify(run.report)],
      holdoutSecrets: tasks.map((task) => `secret-answer-${task.id}`),
      seed: 42,
    });

    expect(suite.passed).toBe(true);
    expect(suite.elapsedMs).toBeLessThan(30_000);
    expect(suite.checks.map((check) => check.id)).toEqual(["M1", "M2", "M3", "M4", "M5"]);
    expect(suite.checks.every((check) => check.passed)).toBe(true);
  });

  test("M1-M5 checks each fail closed on their negative control cases", async () => {
    const repoDir = initHarnessRepo();
    const tasks = makeHeldOutTasks(59);
    const run = await runEvaluation({
      size: "eval-nightly",
      env: { GOODFETCH_LIVE_EVAL_NIGHTLY: "1", AI_GATEWAY_API_KEY: FAKE_GATEWAY_KEY },
      tasks,
      provenance: {
        commit: "0123456789abcdef",
        gateway: "https://ai-gateway.vercel.sh",
        providerFingerprint: "fp-1",
        localServerVersion: null,
        localModelDigest: null,
        seed: 42,
        promptSnapshotHashes: {},
      },
      writeLog: () => {},
      runTrial: async () => verifiedObservation(),
    });
    const report = run.report;
    if (report === null) {
      throw new Error("expected non-null evaluation report");
    }

    // M1 fail: corrupted gSlo / non-zero prefixMutations.
    const badM1 = checkM1SchemaAndMetadata({
      ...report,
      statistics: { ...report.statistics, prefixMutations: 2 },
    });
    expect(badM1.passed).toBe(false);

    // M2 fail: injected estimator that violates sham A/A null calibration.
    const badM2 = checkM2ShamAA({
      seed: 42,
      evaluateRegression: () => ({
        outcome: "fails",
        n: 59,
        estimatePp: -25,
        ciPp: [-30, -20],
        deltaPp: 10,
      }),
    });
    expect(badM2.passed).toBe(false);

    // M3 fail: blind estimator that misses a -66.7pp synthetic spike.
    const badM3 = checkM3SyntheticSpike({
      seed: 42,
      evaluateRegression: () => ({
        outcome: "passes",
        n: 59,
        estimatePp: 0,
        ciPp: [0, 0],
        deltaPp: 10,
      }),
    });
    expect(badM3.passed).toBe(false);

    // M4 fail: order-biased estimator that returns different estimates when task order reverses.
    const badM4 = checkM4OrderSymmetry({
      seed: 42,
      evaluateEstimatePp: (paired) => (paired[0]?.task === "sym-1" ? 10 : -4),
    });
    expect(badM4.passed).toBe(false);

    // M5 fail: tampered harness + leaked holdout answer.
    writeFileSync(
      join(repoDir, "evals", "src", "evaluations.ts"),
      "export const HARNESS_VERSION = 2;\n",
      "utf8",
    );
    const ledger = createSaltedHoldoutLedger({
      runId: "run-m5-fail",
      ledgerSaltId: "salt-fail",
      entries: [
        {
          taskId: "heldout-1",
          seedSplit: "held-out",
          promptText: "prompt",
          expectedAnswer: "SECRET_VALUE_999",
        },
      ],
    });
    const badM5 = checkM5HarnessAndHoldout({
      parity: verifyHarnessParity({ repoRoot: repoDir, ref: "origin/main" }),
      holdoutLedger: ledger,
      promptAndArtifactTexts: ["Oops SECRET_VALUE_999 leaked"],
      holdoutSecrets: ["SECRET_VALUE_999"],
    });
    expect(badM5.passed).toBe(false);
    expect(badM5.details.length).toBeGreaterThanOrEqual(2);
  });

  test("CLI meta-checks command passes deterministically with zero live model calls", async () => {
    let stdout = "";
    const code = await runCli(["meta-checks"], {
      env: {},
      writeStdout: (chunk) => {
        stdout += chunk;
      },
      writeStderr: () => {},
    });
    expect(code).toBe(0);
    const parsed: unknown = JSON.parse(stdout);
    expect(parsed).toMatchObject({
      passed: true,
    });
  });
});

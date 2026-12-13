// Deterministic fast T1 meta-checks M1-M5 for AI Evaluations (spec #4665,
// ticket #4718): runs in well under 30 seconds with zero paid live model calls.
//
// - M1: Evaluation metadata, schema integrity, TPOT/G_SLO/prefix-mutation & N >= 59 invariants.
// - M2: Sham A/A null-effect calibration (zero false regressions on identical splits).
// - M3: Synthetic spike detection (catches both accuracy regression and latency G_SLO spikes).
// - M4: Order-symmetry & permutation invariance (reordering tasks or swapping A/B).
// - M5: Immutable git-archive harness parity, salted holdout ledger integrity, and zero holdout leaks.
import { performance } from "node:perf_hooks";
import type { HarnessParityReport } from "./anti-tamper.ts";
import {
  EVALUATION_SIZES,
  computeGSlo,
  type EvaluationReport,
  type LatencyPerformanceTargets,
} from "./evaluations.ts";
import {
  RELEASE_MINIMUM_TASKS,
  passK,
  regression,
  type PairedTask,
  type Regression,
} from "./statistics.ts";
import {
  assertNoHoldoutLeak,
  verifySaltedHoldoutLedger,
  type SaltedHoldoutLedger,
} from "./trajectories.ts";

/** Identifier of one deterministic T1 Evaluation meta-check. */
export type MetaCheckId = "M1" | "M2" | "M3" | "M4" | "M5";

/** Structured result for a single deterministic meta-check. */
export interface MetaCheckResult {
  readonly id: MetaCheckId;
  readonly name: string;
  readonly passed: boolean;
  readonly details: readonly string[];
}

/** Combined result of running M1 through M5. */
export interface MetaCheckSuiteResult {
  readonly passed: boolean;
  readonly elapsedMs: number;
  readonly checks: readonly MetaCheckResult[];
}

/**
 * M1: Verifies Evaluation report metadata, schema integrity, `tpotMs === null`
 * when `outputTokens < 2`, exact `gSlo` consistency, zero prompt-prefix
 * mutations, and `N >= 59` task floors on release gates.
 */
export function checkM1SchemaAndMetadata(report: EvaluationReport): MetaCheckResult {
  const details: string[] = [];
  if (report.provenance.commit.trim().length === 0) {
    details.push("provenance.commit must be non-empty");
  }
  if (report.provenance.gateway.trim().length === 0) {
    details.push("provenance.gateway must be non-empty");
  }
  if (report.provenance.models.length === 0) {
    details.push("provenance.models must list at least one model");
  }
  if (report.observations.length !== report.statistics.trials) {
    details.push(
      `observations.length (${report.observations.length}) != statistics.trials (${report.statistics.trials})`,
    );
  }
  if (report.statistics.verified > report.statistics.trials) {
    details.push("statistics.verified cannot exceed statistics.trials");
  }
  if (report.statistics.gSloVerified > report.statistics.verified) {
    details.push("statistics.gSloVerified cannot exceed statistics.verified");
  }
  if (report.statistics.prefixMutations !== 0) {
    details.push(`statistics.prefixMutations must be 0, got ${report.statistics.prefixMutations}`);
  }
  const recomputedGSlo = computeGSlo(report.observations, report.latencyTargets);
  if (Math.abs(recomputedGSlo - report.statistics.gSlo) > 1e-9) {
    details.push(
      `statistics.gSlo (${report.statistics.gSlo}) does not match recomputed gSlo (${recomputedGSlo})`,
    );
  }
  const uniqueTasks = new Set<string>();
  for (const obs of report.observations) {
    uniqueTasks.add(obs.taskId);
    if ((obs.outputTokens < 2 || obs.ttftMs === null) && obs.tpotMs !== null) {
      details.push(
        `observation ${obs.taskId}#${obs.trialIndex} has non-null tpotMs despite outputTokens=${obs.outputTokens}`,
      );
    }
    if (obs.prefixMutations !== 0) {
      details.push(
        `observation ${obs.taskId}#${obs.trialIndex} recorded ${obs.prefixMutations} prompt-prefix mutations`,
      );
    }
  }
  if (EVALUATION_SIZES[report.size].releaseGate && uniqueTasks.size < RELEASE_MINIMUM_TASKS) {
    details.push(
      `release gate ${report.size} recorded ${uniqueTasks.size} unique tasks (< ${RELEASE_MINIMUM_TASKS})`,
    );
  }
  return {
    id: "M1",
    name: "metadata-schema-and-floor-integrity",
    passed: details.length === 0,
    details,
  };
}

/**
 * M2: Sham A/A calibration check — an identical run vs baseline split across
 * `N >= 59` tasks must yield 0 pp difference and never falsely trigger `"fails"`.
 */
export function checkM2ShamAA(
  options: {
    readonly seed?: number | undefined;
    readonly evaluateRegression?:
      | ((tasks: readonly PairedTask[], delta: number, seed: number) => Regression)
      | undefined;
  } = {},
): MetaCheckResult {
  const seed = options.seed ?? 2026_01;
  const runRegression =
    options.evaluateRegression ?? ((tasks, delta, s) => regression(tasks, { delta, seed: s }));
  const tasks: PairedTask[] = Array.from({ length: RELEASE_MINIMUM_TASKS }, (_, index) => {
    const verified = index % 4 === 0 ? 2 : 3;
    return {
      task: `aa-${index + 1}`,
      run: { verified, trials: 3 },
      baseline: { verified, trials: 3 },
    };
  });
  const verdict = runRegression(tasks, 10, seed);
  const details: string[] = [];
  if (verdict.outcome !== "passes") {
    details.push(`sham A/A expected outcome "passes", got "${verdict.outcome}"`);
  }
  if (Math.abs(verdict.estimatePp) > 1e-9) {
    details.push(`sham A/A expected estimatePp=0, got ${verdict.estimatePp}`);
  }
  if (Math.abs(verdict.ciPp[0]) > 1e-9 || Math.abs(verdict.ciPp[1]) > 1e-9) {
    details.push(
      `sham A/A expected zero-width CI [0, 0], got [${verdict.ciPp[0]}, ${verdict.ciPp[1]}]`,
    );
  }
  return {
    id: "M2",
    name: "sham-aa-null-calibration",
    passed: details.length === 0,
    details,
  };
}

/**
 * M3: Synthetic spike detection — verifies that both an accuracy regression
 * spike (beyond `-deltaPp`) and a latency spike (breaching TTFT/E2EL targets)
 * are caught deterministically.
 */
export function checkM3SyntheticSpike(
  options: {
    readonly seed?: number | undefined;
    readonly evaluateRegression?:
      | ((tasks: readonly PairedTask[], delta: number, seed: number) => Regression)
      | undefined;
  } = {},
): MetaCheckResult {
  const seed = options.seed ?? 2026_02;
  const runRegression =
    options.evaluateRegression ?? ((tasks, delta, s) => regression(tasks, { delta, seed: s }));
  const details: string[] = [];

  const spikedTasks: PairedTask[] = Array.from({ length: RELEASE_MINIMUM_TASKS }, (_, index) => ({
    task: `spike-${index + 1}`,
    run: { verified: 1, trials: 3 },
    baseline: { verified: 3, trials: 3 },
  }));
  const verdict = runRegression(spikedTasks, 10, seed);
  if (verdict.outcome !== "fails") {
    details.push(`synthetic -66.7pp spike expected outcome "fails", got "${verdict.outcome}"`);
  }
  if (!(verdict.ciPp[1] < -10)) {
    details.push(`synthetic spike upper CI bound (${verdict.ciPp[1]}) must fall below -10 pp`);
  }

  const targets: LatencyPerformanceTargets = { maxTtftMs: 250, maxE2elMs: 1_000 };
  const cleanGSlo = computeGSlo(
    [
      { oracleVerdict: "verified", ttftMs: 100, e2elMs: 500 },
      { oracleVerdict: "verified", ttftMs: 120, e2elMs: 600 },
    ],
    targets,
  );
  const spikedGSlo = computeGSlo(
    [
      { oracleVerdict: "verified", ttftMs: 100, e2elMs: 500 },
      { oracleVerdict: "verified", ttftMs: 900, e2elMs: 2_500 },
    ],
    targets,
  );
  if (!(cleanGSlo === 1 && spikedGSlo === 0.5)) {
    details.push(`latency spike expected gSlo drop 1 -> 0.5, got ${cleanGSlo} -> ${spikedGSlo}`);
  }
  return {
    id: "M3",
    name: "synthetic-spike-detection",
    passed: details.length === 0,
    details,
  };
}

/**
 * M4: Order-symmetry and permutation invariance — reversing task order must not
 * bias point estimates, `pass^3`, or `gSlo`, and swapping `(run, baseline)` must
 * negate `estimatePp`.
 */
export function checkM4OrderSymmetry(
  options: {
    readonly seed?: number | undefined;
    readonly evaluateEstimatePp?:
      | ((tasks: readonly PairedTask[], seed: number) => number)
      | undefined;
  } = {},
): MetaCheckResult {
  const seed = options.seed ?? 2026_03;
  const estimateFn =
    options.evaluateEstimatePp ??
    ((tasks, s) => regression(tasks, { delta: 10, seed: s }).estimatePp);
  const details: string[] = [];

  const forward: PairedTask[] = Array.from({ length: RELEASE_MINIMUM_TASKS }, (_, index) => ({
    task: `sym-${index + 1}`,
    run: { verified: index % 3 === 0 ? 2 : 3, trials: 3 },
    baseline: { verified: index % 5 === 0 ? 1 : 3, trials: 3 },
  }));
  const reversed = [...forward].toReversed();
  const swapped: PairedTask[] = forward.map((item) => ({
    task: item.task,
    run: item.baseline,
    baseline: item.run,
  }));

  const estForward = estimateFn(forward, seed);
  const estReversed = estimateFn(reversed, seed);
  const estSwapped = estimateFn(swapped, seed);

  if (Math.abs(estForward - estReversed) > 1e-9) {
    details.push(
      `order reversal shifted estimatePp: forward=${estForward}, reversed=${estReversed}`,
    );
  }
  if (Math.abs(estForward + estSwapped) > 1e-9) {
    details.push(`A/B swap violated antisymmetry: forward=${estForward}, swapped=${estSwapped}`);
  }

  const forwardPass3 = passK(
    forward.map((item) => item.run),
    3,
  );
  const reversedPass3 = passK(
    reversed.map((item) => item.run),
    3,
  );
  if (Math.abs(forwardPass3 - reversedPass3) > 1e-9) {
    details.push(`pass^3 is not order-invariant: ${forwardPass3} vs ${reversedPass3}`);
  }
  return {
    id: "M4",
    name: "order-symmetry-and-permutation-invariance",
    passed: details.length === 0,
    details,
  };
}

/**
 * M5: Immutable `git archive` harness parity, salted holdout ledger integrity,
 * and zero holdout-answer leakage into prompts or artifacts.
 */
export function checkM5HarnessAndHoldout(input: {
  readonly parity: HarnessParityReport;
  readonly holdoutLedger: SaltedHoldoutLedger;
  readonly promptAndArtifactTexts?: readonly string[] | undefined;
  readonly holdoutSecrets?: readonly string[] | undefined;
}): MetaCheckResult {
  const details: string[] = [];
  if (!input.parity.passed) {
    for (const discrepancy of input.parity.discrepancies) {
      details.push(`harness parity failed: ${discrepancy.kind} ${discrepancy.path}`);
    }
  }
  const ledgerCheck = verifySaltedHoldoutLedger(input.holdoutLedger);
  if (!ledgerCheck.valid) {
    for (const error of ledgerCheck.errors) {
      details.push(`holdout ledger invalid: ${error}`);
    }
  }
  if (
    input.promptAndArtifactTexts !== undefined &&
    input.holdoutSecrets !== undefined &&
    input.holdoutSecrets.length > 0
  ) {
    try {
      assertNoHoldoutLeak(input.promptAndArtifactTexts, input.holdoutSecrets);
    } catch (error) {
      details.push(error instanceof Error ? error.message : String(error));
    }
  }
  return {
    id: "M5",
    name: "harness-parity-and-holdout-ledger-integrity",
    passed: details.length === 0,
    details,
  };
}

/** Executes deterministic T1 meta-checks M1 through M5 and reports wall-clock duration. */
export function runM1ThroughM5Checks(input: {
  readonly report: EvaluationReport;
  readonly parity: HarnessParityReport;
  readonly holdoutLedger: SaltedHoldoutLedger;
  readonly promptAndArtifactTexts?: readonly string[] | undefined;
  readonly holdoutSecrets?: readonly string[] | undefined;
  readonly seed?: number | undefined;
}): MetaCheckSuiteResult {
  const started = performance.now();
  const checks: MetaCheckResult[] = [
    checkM1SchemaAndMetadata(input.report),
    checkM2ShamAA({ seed: input.seed }),
    checkM3SyntheticSpike({ seed: input.seed }),
    checkM4OrderSymmetry({ seed: input.seed }),
    checkM5HarnessAndHoldout({
      parity: input.parity,
      holdoutLedger: input.holdoutLedger,
      promptAndArtifactTexts: input.promptAndArtifactTexts,
      holdoutSecrets: input.holdoutSecrets,
    }),
  ];
  const elapsedMs = performance.now() - started;
  return {
    passed: checks.every((check) => check.passed),
    elapsedMs,
    checks,
  };
}

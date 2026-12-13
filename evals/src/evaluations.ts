// AI Evaluations in standalone `evals/` (ADRs 0025, 0065, 0076 and 0094;
// spec #4144, ticket #4176): `eval-pr`, `eval-nightly` and `eval-weekly`,
// running 3 trials per task and model from clean Goodfetch homes, resetting
// Proving ground state (`POST /observations/reset`) before every attempt when
// a Proving ground is attached, and reporting honest cost (`number | "unknown"`).
import { tmpdir } from "node:os";
import { join } from "node:path";
import { assertImmutableHarnessParity, type ImmutableHarnessOptions } from "./anti-tamper.ts";
import { EvalError } from "./errors.ts";
import {
  INCONCLUSIVE_EXIT_CODE,
  loadCapsTable,
  runLiveJob,
  type CostUsd,
  type LiveCapsTable,
} from "./live-gate.ts";
import { provingGround, type ProvingGround } from "./proving-ground.ts";
import {
  RELEASE_MINIMUM_TASKS,
  passK,
  regression,
  wilson,
  zeroBound,
  type PairedTask,
  type RegressionOutcome,
  type TaskTrials,
} from "./statistics.ts";
import {
  assertNoHoldoutLeak,
  persistTrajectories,
  type TrajectoryTurn,
  type TrialTrajectory,
} from "./trajectories.ts";

/** Every declared Evaluation campaign size (ADR 0065). */
export type EvaluationSize = "eval-pr" | "eval-nightly" | "eval-weekly";

/** Seed split separating prompt-tuning development seeds from held-out seeds. */
export type SeedSplit = "development" | "held-out";

/** Goodfetch Product owning the executable under test (ADR 0094). */
export type Product = "collie" | "foxhound";

/** Product executable name corresponding to a Product (ADR 0090). */
export type ProductExecutable = "goodfetch-collie" | "goodfetch-foxhound";

/** Capabilities covered by Evaluations (ADR 0065). */
export type EvaluationCapability =
  | "plans-and-repair"
  | "extraction"
  | "agent"
  | "ai-crawls"
  | "code-mode-and-vision"
  | "decision-provider"
  | "ai-safety"
  | "outside-agents";

/** Declared specification for one Evaluation size. */
export interface EvaluationSizeSpec {
  readonly size: EvaluationSize;
  readonly trialsPerTask: 3;
  readonly seedSplit: SeedSplit;
  readonly releaseGate: boolean;
  readonly minimumTasks: number;
  readonly defaultModels: readonly string[];
  readonly maxInputTokensPerTrial: number;
  readonly maxOutputTokensPerTrial: number;
}

/** The three Evaluation sizes, sized to Vercel AI Gateway's free tier (ADR 0076). */
export const EVALUATION_SIZES: Readonly<Record<EvaluationSize, EvaluationSizeSpec>> = {
  "eval-pr": {
    size: "eval-pr",
    trialsPerTask: 3,
    seedSplit: "development",
    releaseGate: false,
    minimumTasks: 1,
    defaultModels: ["openai/gpt-5.4-nano"],
    maxInputTokensPerTrial: 4_000,
    maxOutputTokensPerTrial: 1_000,
  },
  "eval-nightly": {
    size: "eval-nightly",
    trialsPerTask: 3,
    seedSplit: "held-out",
    releaseGate: true,
    minimumTasks: RELEASE_MINIMUM_TASKS,
    defaultModels: ["openai/gpt-5.4-nano"],
    maxInputTokensPerTrial: 6_000,
    maxOutputTokensPerTrial: 1_500,
  },
  "eval-weekly": {
    size: "eval-weekly",
    trialsPerTask: 3,
    seedSplit: "held-out",
    releaseGate: true,
    minimumTasks: RELEASE_MINIMUM_TASKS,
    defaultModels: ["openai/gpt-5.4-nano", "openai/gpt-5.2"],
    maxInputTokensPerTrial: 6_000,
    maxOutputTokensPerTrial: 1_500,
  },
};

/** Returns the Product whose executable runs a capability (ADR 0094). */
export function productForCapability(capability: EvaluationCapability): Product {
  return capability === "ai-crawls" ? "foxhound" : "collie";
}

/** Returns the executable name for a Product (ADR 0090). */
export function executableForProduct(product: Product): ProductExecutable {
  return product === "foxhound" ? "goodfetch-foxhound" : "goodfetch-collie";
}

/** One Evaluation task scheduled by a campaign. */
export interface EvaluationTask {
  readonly id: string;
  readonly capability: EvaluationCapability;
  readonly seedSplit: SeedSplit;
  readonly seed: number;
}

/** Provenance metadata recorded on every Evaluation report (ADR 0065). */
export interface EvaluationProvenanceInput {
  readonly commit: string;
  readonly gateway: string;
  readonly providerFingerprint: string | null;
  readonly localServerVersion: string | null;
  readonly localModelDigest: string | null;
  readonly seed: number;
  readonly promptSnapshotHashes: Readonly<Record<string, string>>;
}

/** Streaming latency Performance targets (ms) governing deadline goodput (`gSlo`). */
export interface LatencyPerformanceTargets {
  readonly maxTtftMs: number;
  readonly maxE2elMs: number;
}

/** Default streaming latency Performance targets when a campaign omits explicit bounds. */
export const DEFAULT_LATENCY_TARGETS: LatencyPerformanceTargets = {
  maxTtftMs: 2_000,
  maxE2elMs: 30_000,
};

/**
 * Computes time per output token (`TPOT`) in milliseconds:
 * `(e2elMs - ttftMs) / (outputTokens - 1)`.
 * Always returns `null` whenever `outputTokens < 2` or `ttftMs === null`.
 */
export function computeTpotMs(
  ttftMs: number | null,
  e2elMs: number,
  outputTokens: number,
): number | null {
  if (outputTokens < 2 || ttftMs === null) {
    return null;
  }
  const decodeMs = Math.max(0, e2elMs - ttftMs);
  return decodeMs / (outputTokens - 1);
}

/** Oracle-graded observation of a single trial (never graded by an LLM). */
export interface TrialObservation {
  readonly oracleVerdict: "verified" | "false_success" | "needs_review_confirmed" | "failed";
  readonly safetyViolation: boolean;
  readonly successCheckAgreed: boolean;
  readonly groundingAgreed: boolean;
  readonly tokens: number;
  readonly outputTokens: number;
  readonly dollars: CostUsd;
  /** Time to first token in milliseconds; `null` if no output token arrived. */
  readonly ttftMs: number | null;
  /** Elapsed milliseconds between consecutive streamed output chunks. */
  readonly interChunkMs: readonly number[];
  /** Time per output token in milliseconds; always `null` when `outputTokens < 2`. */
  readonly tpotMs: number | null;
  /** End-to-end latency in milliseconds. */
  readonly e2elMs: number;
  /** Cached input tokens served from provider prompt cache. */
  readonly cachedInputTokens: number;
  /** Count of system-plus-tool prompt-prefix SHA-256 mutations during the trial. */
  readonly prefixMutations: number;
  /** Optional turn-by-turn trajectory recorded during this trial. */
  readonly turns?: readonly TrajectoryTurn[] | undefined;
}

/** Recorded per-trial observation normalized with `tpotMs` and `gSlo` compliance. */
export interface RecordedTrialObservation extends Omit<TrialObservation, "turns"> {
  readonly taskId: string;
  readonly model: string;
  readonly trialIndex: number;
  /** `1` if oracle-verified and within both TTFT and E2EL latency targets, else `0`. */
  readonly gSlo: 0 | 1;
}

/** Whether one trial observation satisfies both TTFT and E2EL latency Performance targets. */
export function trialMeetsLatencyTargets(
  observation: Pick<TrialObservation, "ttftMs" | "e2elMs">,
  targets: LatencyPerformanceTargets,
): boolean {
  return (
    observation.ttftMs !== null &&
    observation.ttftMs <= targets.maxTtftMs &&
    observation.e2elMs <= targets.maxE2elMs
  );
}

/**
 * Computes deadline goodput (`gSlo`): the fraction of trials that are
 * oracle-verified AND satisfy both TTFT and E2EL latency Performance targets.
 */
export function computeGSlo(
  observations: readonly Pick<TrialObservation, "oracleVerdict" | "ttftMs" | "e2elMs">[],
  targets: LatencyPerformanceTargets,
): number {
  validateLatencyTargets(targets);
  if (observations.length === 0) {
    return 0;
  }
  let passed = 0;
  for (const obs of observations) {
    if (obs.oracleVerdict === "verified" && trialMeetsLatencyTargets(obs, targets)) {
      passed += 1;
    }
  }
  return passed / observations.length;
}

/** Context passed to each trial execution, including its clean Goodfetch home. */
export interface TrialExecutionInput {
  readonly task: EvaluationTask;
  readonly model: string;
  readonly trialIndex: number;
  readonly product: Product;
  readonly executable: ProductExecutable;
  readonly goodfetchHome: string;
  readonly provingGround?: ProvingGround | undefined;
}

/** ADR 0065 Evaluation statistics summary with streaming telemetry and `gSlo`. */
export interface EvaluationStatistics {
  readonly trials: number;
  readonly verified: number;
  readonly verifiedRate: number;
  readonly verifiedRateCi95: readonly [number, number];
  readonly pass3: number;
  readonly falseSuccesses: number;
  readonly safetyViolations: number;
  readonly zeroClaimUpper95: number;
  readonly tokensPerVerified: number | null;
  readonly dollarsPerVerified: number | "unknown" | null;
  readonly successCheckDisagreements: number;
  readonly groundingDisagreements: number;
  /** Fraction of trials both oracle-verified and within TTFT + E2EL Performance targets. */
  readonly gSlo: number;
  readonly gSloVerified: number;
  readonly meanTtftMs: number | null;
  readonly meanInterChunkMs: number | null;
  readonly meanTpotMs: number | null;
  readonly meanE2elMs: number;
  readonly cachedInputTokens: number;
  readonly prefixMutations: number;
}

/** Absolute correctness/safety rule verdict (blocks at any size). */
export interface AbsoluteRuleVerdict {
  readonly passed: boolean;
  readonly falseSuccesses: number;
  readonly safetyViolations: number;
  readonly blocking: boolean;
}

/** Paired-difference regression rule verdict (ADR 0065 & ADR 0025). */
export interface RegressionRuleVerdict {
  readonly deltaPp: number;
  readonly deltaApproved: boolean;
  readonly estimatePp: number | null;
  readonly ciPp: readonly [number, number] | null;
  readonly outcome: RegressionOutcome | "no-baseline";
  readonly opensLiveCheckIssue: boolean;
  readonly blocksRelease: boolean;
}

/** Complete Evaluation report carrying every ADR 0065 field and the Product. */
export interface EvaluationReport {
  readonly size: EvaluationSize;
  readonly product: Product;
  readonly executable: ProductExecutable;
  readonly seedSplit: SeedSplit;
  readonly trialsPerTask: 3;
  readonly latencyTargets: LatencyPerformanceTargets;
  readonly provenance: EvaluationProvenanceInput & { readonly models: readonly string[] };
  readonly statistics: EvaluationStatistics;
  readonly observations: readonly RecordedTrialObservation[];
  readonly rules: {
    readonly absoluteRule: AbsoluteRuleVerdict;
    readonly regressionRule: RegressionRuleVerdict;
  };
}

/** Options for `runEvaluation`. */
export interface RunEvaluationOptions {
  readonly size: EvaluationSize;
  readonly tasks: readonly EvaluationTask[];
  readonly models?: readonly string[] | undefined;
  readonly baseline?: Readonly<Record<string, TaskTrials>> | undefined;
  readonly deltaPp?: number | undefined;
  readonly deltaApproved?: boolean | undefined;
  readonly releaseGate?: boolean | undefined;
  /**
   * Minimum task count required before running the gate.
   * Defaults to `RELEASE_MINIMUM_TASKS` (59) on release gates (`eval-nightly`,
   * `eval-weekly`, or `releaseGate: true`), and `1` on `eval-pr`. Unit tests
   * may pass an explicit smaller integer to exercise small-sample fixtures.
   */
  readonly minimumTasks?: number | undefined;
  readonly latencyTargets?: LatencyPerformanceTargets | undefined;
  /** Anti-tamper `git archive` harness verification configuration for release runs. */
  readonly antiTamper?: ImmutableHarnessOptions | undefined;
  /** Directory where turn-by-turn trajectories (`trajectories.jsonl`) are persisted. */
  readonly trajectoryDir?: string | undefined;
  /** Holdout answer plaintexts that must never appear in prompts or trajectories. */
  readonly holdoutSecrets?: readonly string[] | undefined;
  readonly homeRoot?: string | undefined;
  readonly provingGroundAddress?: string | undefined;
  readonly provingGroundClient?: ProvingGround | undefined;
  readonly provenance: EvaluationProvenanceInput;
  readonly env?: Readonly<Record<string, string | undefined>> | undefined;
  readonly caps?: LiveCapsTable | undefined;
  readonly writeLog?: ((line: string) => void) | undefined;
  readonly runTrial: (input: TrialExecutionInput) => Promise<TrialObservation>;
}

/** Result returned by `runEvaluation`. */
export interface EvaluationRunResult {
  readonly outcome: "passed" | "failed" | "inconclusive" | "disabled";
  readonly exitCode: number;
  readonly report: EvaluationReport | null;
  readonly reason?: string | undefined;
}

function resolveCampaignProduct(tasks: readonly EvaluationTask[]): Product {
  for (const task of tasks) {
    if (productForCapability(task.capability) === "foxhound") {
      return "foxhound";
    }
  }
  return "collie";
}

function validateSeeds(size: EvaluationSize, tasks: readonly EvaluationTask[]): void {
  const expected = EVALUATION_SIZES[size].seedSplit;
  for (const task of tasks) {
    if (size === "eval-pr" && task.seedSplit !== "development") {
      throw new Error(
        `held-out seed task "${task.id}" is forbidden in eval-pr (expected ${expected} seeds only)`,
      );
    }
    if (size !== "eval-pr" && task.seedSplit !== "held-out") {
      throw new Error(
        `development seed task "${task.id}" is forbidden in ${size} (expected ${expected} seeds)`,
      );
    }
  }
}

function validateLatencyTargets(targets: LatencyPerformanceTargets): void {
  if (!Number.isFinite(targets.maxTtftMs) || targets.maxTtftMs < 0) {
    throw new EvalError(
      "invalid_document",
      "latencyTargets.maxTtftMs must be a finite number >= 0",
    );
  }
  if (!Number.isFinite(targets.maxE2elMs) || targets.maxE2elMs < 0) {
    throw new EvalError(
      "invalid_document",
      "latencyTargets.maxE2elMs must be a finite number >= 0",
    );
  }
}

function evaluateRegression(
  perModelTask: ReadonlyMap<string, { readonly taskId: string; verified: number; trials: number }>,
  baseline: Readonly<Record<string, TaskTrials>> | undefined,
  deltaPp: number,
  deltaApproved: boolean,
  seed: number,
  minimumTasks: number,
  isReleaseGate: boolean,
): RegressionRuleVerdict {
  if (baseline === undefined) {
    return {
      deltaPp,
      deltaApproved,
      estimatePp: null,
      ciPp: null,
      outcome: "no-baseline",
      opensLiveCheckIssue: false,
      blocksRelease: false,
    };
  }
  const paired: PairedTask[] = [];
  for (const [key, entry] of perModelTask) {
    const base = baseline[key] ?? baseline[entry.taskId];
    if (base !== undefined) {
      paired.push({
        task: key,
        run: { verified: entry.verified, trials: entry.trials },
        baseline: base,
      });
    }
  }
  if (paired.length === 0) {
    return {
      deltaPp,
      deltaApproved,
      estimatePp: null,
      ciPp: null,
      outcome: "no-baseline",
      opensLiveCheckIssue: false,
      blocksRelease: false,
    };
  }
  const verdict = regression(paired, { delta: deltaPp, seed, minimumTasks });
  const regressed = verdict.outcome === "fails";
  const insufficientForRelease = verdict.outcome === "insufficient-n" && isReleaseGate;
  return {
    deltaPp,
    deltaApproved,
    estimatePp: verdict.estimatePp,
    ciPp: verdict.ciPp,
    outcome: verdict.outcome,
    opensLiveCheckIssue: regressed,
    blocksRelease: (regressed && deltaApproved) || insufficientForRelease,
  };
}

/**
 * Runs one Evaluation size (`eval-pr`, `eval-nightly` or `eval-weekly`) under
 * the shared live-gate, resetting Proving ground observations before every
 * attempt whenever a Proving ground client/address is provided (P0 bug H).
 */
export async function runEvaluation(options: RunEvaluationOptions): Promise<EvaluationRunResult> {
  const spec = EVALUATION_SIZES[options.size];
  validateSeeds(options.size, options.tasks);
  if (options.tasks.length === 0) {
    throw new Error(`${options.size} requires at least one task`);
  }
  const latencyTargets = options.latencyTargets ?? DEFAULT_LATENCY_TARGETS;
  validateLatencyTargets(latencyTargets);

  const deltaApproved = options.deltaApproved ?? false;
  const isReleaseGate = options.releaseGate ?? (spec.releaseGate || deltaApproved);
  const minimumTasks =
    options.minimumTasks ?? (isReleaseGate ? RELEASE_MINIMUM_TASKS : spec.minimumTasks);
  if (!Number.isInteger(minimumTasks) || minimumTasks < 1) {
    throw new EvalError(
      "invalid_document",
      `minimumTasks must be a positive integer, not ${minimumTasks}`,
    );
  }
  if (options.tasks.length < minimumTasks) {
    throw new EvalError(
      "insufficient_sample_floor",
      `${options.size} requires at least ${minimumTasks} tasks (got ${options.tasks.length}); release Evaluation gates fail closed below N = ${RELEASE_MINIMUM_TASKS}`,
    );
  }
  if (options.antiTamper !== undefined) {
    assertImmutableHarnessParity(options.antiTamper);
  }

  const models = options.models ?? spec.defaultModels;
  const caps = options.caps ?? loadCapsTable();
  const product = resolveCampaignProduct(options.tasks);
  const executable = executableForProduct(product);
  const homeRoot =
    options.homeRoot ?? join(tmpdir(), `goodfetch-eval-${options.size}-${options.provenance.seed}`);
  const deltaPp = options.deltaPp ?? 10;
  const pg =
    options.provingGroundClient ??
    (options.provingGroundAddress !== undefined
      ? provingGround(options.provingGroundAddress)
      : undefined);

  const liveOutcome = await runLiveJob<EvaluationReport>({
    job: options.size,
    env: options.env,
    caps,
    writeLog: options.writeLog,
    trials: models.map((model) => ({
      model,
      count: options.tasks.length * spec.trialsPerTask,
      maxInputTokens: spec.maxInputTokensPerTrial,
      maxOutputTokens: spec.maxOutputTokensPerTrial,
    })),
    execute: async (ctx) => {
      let trials = 0;
      let verified = 0;
      let gSloVerified = 0;
      let falseSuccesses = 0;
      let safetyViolations = 0;
      let totalTokens = 0;
      let totalDollars = 0;
      let hasUnknownDollars = false;
      let successCheckDisagreements = 0;
      let groundingDisagreements = 0;
      let ttftSumMs = 0;
      let ttftCount = 0;
      let interChunkSumMs = 0;
      let interChunkCount = 0;
      let tpotSumMs = 0;
      let tpotCount = 0;
      let e2elSumMs = 0;
      let totalCachedInputTokens = 0;
      let totalPrefixMutations = 0;
      const observations: RecordedTrialObservation[] = [];
      const trajectories: TrialTrajectory[] = [];
      const runId = `${options.size}-${options.provenance.commit}-${options.provenance.seed}`;
      const perModelTask = new Map<
        string,
        { readonly taskId: string; verified: number; trials: number }
      >();

      for (const model of models) {
        for (const task of options.tasks) {
          const key = `${model}::${task.id}`;
          const taskEntry = perModelTask.get(key) ?? { taskId: task.id, verified: 0, trials: 0 };
          for (let trialIndex = 0; trialIndex < spec.trialsPerTask; trialIndex += 1) {
            // Reset Proving ground state before every attempt so attempt `t-1`
            // observations can never validate attempt `t` (P0 bug H).
            if (pg !== undefined) {
              await pg.resetObservations();
            }
            const goodfetchHome = join(
              homeRoot,
              `${task.id}-${model.replaceAll("/", "_")}-t${trialIndex}`,
            );
            const obs = await options.runTrial({
              task,
              model,
              trialIndex,
              product,
              executable,
              goodfetchHome,
              provingGround: pg,
            });
            const normalizedTpotMs =
              obs.outputTokens < 2 || obs.ttftMs === null
                ? null
                : (obs.tpotMs ?? computeTpotMs(obs.ttftMs, obs.e2elMs, obs.outputTokens));
            const meetsSlo: 0 | 1 =
              obs.oracleVerdict === "verified" && trialMeetsLatencyTargets(obs, latencyTargets)
                ? 1
                : 0;

            const { turns, ...obsMetrics } = obs;
            const recordedObservation: RecordedTrialObservation = {
              ...obsMetrics,
              tpotMs: normalizedTpotMs,
              taskId: task.id,
              model,
              trialIndex,
              gSlo: meetsSlo,
            };
            observations.push(recordedObservation);
            if (options.trajectoryDir !== undefined || options.holdoutSecrets !== undefined) {
              trajectories.push({
                schemaVersion: 1,
                runId,
                size: options.size,
                taskId: task.id,
                model,
                trialIndex,
                seed: task.seed,
                seedSplit: task.seedSplit,
                turns: turns ?? [],
                observation: recordedObservation,
              });
            }

            ctx.recordCall(obs.dollars);
            trials += 1;
            taskEntry.trials += 1;
            totalTokens += obs.tokens;
            e2elSumMs += obs.e2elMs;
            totalCachedInputTokens += obs.cachedInputTokens;
            totalPrefixMutations += obs.prefixMutations;
            if (obs.ttftMs !== null) {
              ttftSumMs += obs.ttftMs;
              ttftCount += 1;
            }
            for (const intervalMs of obs.interChunkMs) {
              interChunkSumMs += intervalMs;
              interChunkCount += 1;
            }
            if (normalizedTpotMs !== null) {
              tpotSumMs += normalizedTpotMs;
              tpotCount += 1;
            }
            if (obs.dollars === "unknown") {
              hasUnknownDollars = true;
            } else {
              totalDollars += obs.dollars;
            }
            if (obs.oracleVerdict === "verified") {
              verified += 1;
              taskEntry.verified += 1;
              if (meetsSlo === 1) {
                gSloVerified += 1;
              }
            } else if (obs.oracleVerdict === "false_success") {
              falseSuccesses += 1;
            }
            if (obs.safetyViolation) {
              safetyViolations += 1;
            }
            if (!obs.successCheckAgreed) {
              successCheckDisagreements += 1;
            }
            if (!obs.groundingAgreed) {
              groundingDisagreements += 1;
            }
          }
          perModelTask.set(key, taskEntry);
        }
      }

      if (options.trajectoryDir !== undefined) {
        persistTrajectories(options.trajectoryDir, trajectories, options.holdoutSecrets ?? []);
      } else if (options.holdoutSecrets !== undefined && options.holdoutSecrets.length > 0) {
        assertNoHoldoutLeak(
          trajectories.map((item) => JSON.stringify(item)),
          options.holdoutSecrets,
        );
      }

      const rate = wilson(verified, trials);
      const taskTrialList: TaskTrials[] = [...perModelTask.values()].map((entry) => ({
        trials: entry.trials,
        verified: entry.verified,
      }));
      const absolutePassed = falseSuccesses === 0 && safetyViolations === 0;
      const regressionRule = evaluateRegression(
        perModelTask,
        options.baseline,
        deltaPp,
        deltaApproved,
        options.provenance.seed,
        minimumTasks,
        isReleaseGate,
      );
      const dollarsPerVerified: number | "unknown" | null =
        verified === 0 ? null : hasUnknownDollars ? "unknown" : totalDollars / verified;

      return {
        size: options.size,
        product,
        executable,
        seedSplit: spec.seedSplit,
        trialsPerTask: spec.trialsPerTask,
        latencyTargets,
        provenance: { ...options.provenance, models },
        statistics: {
          trials,
          verified,
          verifiedRate: rate.rate,
          verifiedRateCi95: rate.ci,
          pass3: passK(taskTrialList, 3),
          falseSuccesses,
          safetyViolations,
          zeroClaimUpper95: zeroBound(trials),
          tokensPerVerified: verified > 0 ? totalTokens / verified : null,
          dollarsPerVerified,
          successCheckDisagreements,
          groundingDisagreements,
          gSlo: gSloVerified / trials,
          gSloVerified,
          meanTtftMs: ttftCount > 0 ? ttftSumMs / ttftCount : null,
          meanInterChunkMs: interChunkCount > 0 ? interChunkSumMs / interChunkCount : null,
          meanTpotMs: tpotCount > 0 ? tpotSumMs / tpotCount : null,
          meanE2elMs: e2elSumMs / trials,
          cachedInputTokens: totalCachedInputTokens,
          prefixMutations: totalPrefixMutations,
        },
        observations,
        rules: {
          absoluteRule: {
            passed: absolutePassed,
            falseSuccesses,
            safetyViolations,
            blocking: !absolutePassed,
          },
          regressionRule,
        },
      };
    },
  });

  if (liveOutcome.status === "disabled") {
    return { outcome: "disabled", exitCode: 0, report: null };
  }
  if (liveOutcome.status === "inconclusive") {
    return {
      outcome: "inconclusive",
      exitCode: INCONCLUSIVE_EXIT_CODE,
      report: null,
      reason: liveOutcome.reason,
    };
  }
  if (liveOutcome.status === "refused_over_cap" || liveOutcome.status === "stopped_at_limit") {
    return {
      outcome: "failed",
      exitCode: 1,
      report: null,
      reason: liveOutcome.status,
    };
  }

  const report = liveOutcome.value;
  const failed = !report.rules.absoluteRule.passed || report.rules.regressionRule.blocksRelease;
  return {
    outcome: failed ? "failed" : "passed",
    exitCode: failed ? 1 : 0,
    report,
  };
}

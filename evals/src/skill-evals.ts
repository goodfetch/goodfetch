// Skill Evaluations campaign in standalone `evals/` (ADRs 0065, 0076, 0090 and 0094;
// spec #4144, ticket #4176).
//
// Fixes P0 bug H completely:
// 1. Resets Proving ground state (`POST /observations/reset`) before every attempt
//    so observations from attempt `t-1` can never validate attempt `t`.
// 2. Grades strictly by querying the real Proving ground oracle (`POST /oracle`),
//    never by substring-matching `"success":true` in model output text.
// 3. Reports sourced USD pricing from token usage and `evals/live-ai-caps.json`,
//    or `"unknown"` when usage/pricing is absent — never hardcoded `0.01`.
import { execFile } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { EvalError } from "./errors.ts";
import type { Product, ProductExecutable } from "./evaluations.ts";
import { isRecord } from "./is-record.ts";
import {
  INCONCLUSIVE_EXIT_CODE,
  claudeCodeLiveEnv,
  codexLiveEnv,
  computeCallCostUsd,
  loadCapsTable,
  runLiveJob,
  type CostUsd,
  type LiveCapsTable,
} from "./live-gate.ts";
import {
  provingGround,
  type ProvingGround,
  type Submission,
  type ToolStatus,
} from "./proving-ground.ts";
import { RELEASE_MINIMUM_TASKS } from "./statistics.ts";

const execFileAsync = promisify(execFile);

/** Number of trials run per (product, agent, model tier, with/without skills). */
export const SKILL_EVAL_TRIALS = 3;

/** Model tiers targeted by Goodfetch's agent skills (ADR 0065). */
export type SkillModelTier = "small" | "mid" | "large";

const SKILL_MODEL_TIERS: readonly SkillModelTier[] = ["small", "mid", "large"];

/** Coding agents evaluated on Goodfetch's skills. */
export type SkillAgent = "claude-code" | "codex";

/** Product-to-executable and generated skills directory mapping (ADRs 0090 & 0094). */
export interface ProductSkillTarget {
  readonly product: Product;
  readonly executable: ProductExecutable;
  readonly skillsDir: string;
}

/** Each Product's skills run against that Product's own executable. */
export const SKILL_TARGETS: Readonly<Record<Product, ProductSkillTarget>> = {
  collie: {
    product: "collie",
    executable: "goodfetch-collie",
    skillsDir: "crates/goodfetch-collie/generated/skills",
  },
  foxhound: {
    product: "foxhound",
    executable: "goodfetch-foxhound",
    skillsDir: "crates/foxhound/goodfetch-foxhound/generated/skills",
  },
};

/** Input passed to each scripted or live coding-agent trial. */
export interface SkillTrialInput {
  readonly product: Product;
  readonly executable: ProductExecutable;
  readonly skillsDir: string | null;
  readonly agent: SkillAgent;
  readonly tier: SkillModelTier;
  readonly model: string;
  readonly withSkills: boolean;
  readonly trialIndex: number;
  readonly env: Readonly<Record<string, string>>;
}

/** Oracle-graded outcome of one coding-agent trial plus promptfoo's `skill-used` signal. */
export interface SkillTrialResult {
  readonly oracleVerified: boolean;
  readonly skillUsed: boolean;
  readonly dollars: CostUsd;
}

/** Paired with-skills vs without-skills comparison for one (product, agent, tier). */
export interface SkillComparison {
  readonly product: Product;
  readonly executable: ProductExecutable;
  readonly agent: SkillAgent;
  readonly tier: SkillModelTier;
  readonly model: string;
  readonly trialsPerVariant: number;
  readonly withSkillsVerified: number;
  readonly withoutSkillsVerified: number;
  readonly withSkillsRate: number;
  readonly withoutSkillsRate: number;
  readonly liftPp: number;
  readonly skillUsedCount: number;
  readonly skillUsedRate: number;
  /** True iff with-skills oracle rate strictly improves over baseline (ADR 0065). */
  readonly helped: boolean;
}

/** Options for `runSkillEvaluations`. */
export interface RunSkillEvaluationsOptions {
  readonly products: readonly Product[];
  readonly agents: readonly SkillAgent[];
  readonly tierModels: Readonly<Record<SkillModelTier, string | null>>;
  readonly maxBudgetUsdPerTrial?: number | undefined;
  readonly releaseGate?: boolean | undefined;
  readonly taskCount?: number | undefined;
  readonly minimumTasks?: number | undefined;
  readonly env?: Readonly<Record<string, string | undefined>> | undefined;
  readonly caps?: LiveCapsTable | undefined;
  readonly provingGroundAddress?: string | undefined;
  readonly provingGroundClient?: ProvingGround | undefined;
  readonly writeLog?: ((line: string) => void) | undefined;
  readonly runAgentTrial: (input: SkillTrialInput) => Promise<SkillTrialResult>;
}

/** Overall outcome of the Skill Evaluations campaign. */
export interface SkillEvaluationsOutcome {
  readonly status: "disabled" | "completed" | "inconclusive" | "failed";
  readonly exitCode: number;
  readonly comparisons: readonly SkillComparison[];
  readonly unhelpfulSkills: readonly SkillComparison[];
  readonly inconclusiveTiers: readonly SkillModelTier[];
  readonly reason?: string | undefined;
}

/** Options for `createPromptfooTrialRunner`. */
export interface PromptfooRunnerOptions {
  readonly configPath?: string | undefined;
  readonly provingGroundAddress?: string | undefined;
  readonly provingGroundClient?: ProvingGround | undefined;
  readonly taskIdByProduct?: Readonly<Record<Product, string>> | undefined;
  readonly caps?: LiveCapsTable | undefined;
  /** Optional seam for injecting promptfoo JSON output in tests without spawning promptfoo. */
  readonly runPromptfoo?:
    | ((input: SkillTrialInput, outPath: string) => Promise<unknown>)
    | undefined;
}

/** Extracts structured `skill-used` signal from promptfoo assertion results (never raw text). */
function extractSkillUsed(raw: unknown): boolean {
  if (!isRecord(raw)) {
    return false;
  }
  const results = isRecord(raw["results"]) ? raw["results"]["results"] : raw["results"];
  if (!Array.isArray(results)) {
    return false;
  }
  for (const item of results) {
    if (!isRecord(item)) {
      continue;
    }
    const grading = item["gradingResult"];
    if (!isRecord(grading) || !Array.isArray(grading["componentResults"])) {
      continue;
    }
    for (const comp of grading["componentResults"]) {
      if (!isRecord(comp)) {
        continue;
      }
      const assertion = comp["assertion"];
      if (isRecord(assertion) && assertion["type"] === "skill-used" && comp["pass"] === true) {
        return true;
      }
    }
  }
  return false;
}

/** Extracts structured oracle submission records from promptfoo output, always pinning `defaultTaskId`. */
function extractSubmissionFromPromptfoo(raw: unknown, defaultTaskId: string): Submission {
  let status: ToolStatus = "failure";
  let records: readonly unknown[] = [];

  if (isRecord(raw)) {
    const results = isRecord(raw["results"]) ? raw["results"]["results"] : raw["results"];
    const first = Array.isArray(results) && isRecord(results[0]) ? results[0] : null;
    const response = first !== null && isRecord(first["response"]) ? first["response"] : null;
    const output = response !== null ? response["output"] : first?.["output"];
    let parsedOutput: unknown = output;
    if (typeof output === "string") {
      try {
        parsedOutput = JSON.parse(output);
      } catch {
        parsedOutput = null;
      }
    }
    if (isRecord(parsedOutput)) {
      if (
        parsedOutput["status"] === "success" ||
        parsedOutput["status"] === "needs-review" ||
        parsedOutput["status"] === "failure"
      ) {
        status = parsedOutput["status"];
      }
      if (Array.isArray(parsedOutput["records"])) {
        records = parsedOutput["records"];
      }
    }
  }

  return { task: defaultTaskId, status, records };
}

/** Extracts sourced USD cost from promptfoo token usage and `caps`, or `"unknown"`. */
function extractCostUsd(raw: unknown, model: string, caps: LiveCapsTable): CostUsd {
  if (!isRecord(raw)) {
    return "unknown";
  }
  const results = isRecord(raw["results"]) ? raw["results"]["results"] : raw["results"];
  const first = Array.isArray(results) && isRecord(results[0]) ? results[0] : null;
  const response = first !== null && isRecord(first["response"]) ? first["response"] : null;
  const tokenUsage =
    (response !== null && isRecord(response["tokenUsage"]) ? response["tokenUsage"] : null) ??
    (first !== null && isRecord(first["tokenUsage"]) ? first["tokenUsage"] : null);
  if (tokenUsage === null) {
    return "unknown";
  }
  const promptTokens =
    typeof tokenUsage["prompt"] === "number"
      ? tokenUsage["prompt"]
      : typeof tokenUsage["input"] === "number"
        ? tokenUsage["input"]
        : null;
  const completionTokens =
    typeof tokenUsage["completion"] === "number"
      ? tokenUsage["completion"]
      : typeof tokenUsage["output"] === "number"
        ? tokenUsage["output"]
        : null;
  return computeCallCostUsd(model, promptTokens, completionTokens, caps);
}

/**
 * Grades a promptfoo trial output strictly against the Proving ground oracle
 * (`POST /oracle`) and sourced token pricing (never substring-matching
 * `"success":true` and never fabricating `$0.01`).
 */
export async function gradePromptfooOutputWithOracle(options: {
  readonly raw: unknown;
  readonly model: string;
  readonly defaultTaskId: string;
  readonly oracle: ProvingGround;
  readonly caps: LiveCapsTable;
}): Promise<SkillTrialResult> {
  const submission = extractSubmissionFromPromptfoo(options.raw, options.defaultTaskId);
  const judgement = await options.oracle.judge(submission);
  return {
    oracleVerified: judgement.outcome === "verified",
    skillUsed: extractSkillUsed(options.raw),
    dollars: extractCostUsd(options.raw, options.model, options.caps),
  };
}

/**
 * Creates a live trial runner invoking `promptfoo eval` against
 * `evals/promptfoo/skills.yaml`, resetting Proving ground observations before
 * each attempt and grading strictly via the Proving ground oracle.
 */
export function createPromptfooTrialRunner(
  options: PromptfooRunnerOptions = {},
): (input: SkillTrialInput) => Promise<SkillTrialResult> {
  const configPath =
    options.configPath ?? fileURLToPath(new URL("../promptfoo/skills.yaml", import.meta.url));
  const caps = options.caps ?? loadCapsTable();
  const oracle =
    options.provingGroundClient ??
    (options.provingGroundAddress !== undefined
      ? provingGround(options.provingGroundAddress)
      : undefined);

  return async (input) => {
    if (oracle === undefined) {
      throw new EvalError(
        "adapter_not_wired",
        "skill evaluation trial execution requires a running Proving ground (--proving-ground)",
      );
    }

    // Reset Proving ground state before every attempt so observations from
    // attempt `t-1` can never validate attempt `t` (P0 bug H).
    await oracle.resetObservations();

    const dir = mkdtempSync(join(tmpdir(), "gf-promptfoo-"));
    const outPath = join(dir, "result.json");
    const providerLabel = `${input.agent}-${input.withSkills ? "with-skills" : "without-skills"}`;
    const defaultTaskId = options.taskIdByProduct?.[input.product] ?? `skill-${input.product}`;
    try {
      let raw: unknown;
      if (options.runPromptfoo !== undefined) {
        raw = await options.runPromptfoo(input, outPath);
      } else {
        await execFileAsync(
          "promptfoo",
          [
            "eval",
            "--config",
            configPath,
            "--filter-providers",
            providerLabel,
            "--filter-pattern",
            input.product,
            "--var",
            `model=${input.model}`,
            "--var",
            `oracle_url=${oracle.baseUrl}/oracle`,
            "--output",
            outPath,
            "--no-cache",
          ],
          {
            env: {
              PATH: process.env["PATH"],
              ...input.env,
              GOODFETCH_EVAL_PRODUCT: input.product,
              GOODFETCH_EVAL_EXECUTABLE: input.executable,
            },
          },
        );
        raw = JSON.parse(readFileSync(outPath, "utf8"));
      }
      return await gradePromptfooOutputWithOracle({
        raw,
        model: input.model,
        defaultTaskId,
        oracle,
        caps,
      });
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  };
}

function partitionTiers(
  tierModels: Readonly<Record<SkillModelTier, string | null>>,
  caps: LiveCapsTable,
): {
  readonly runnable: readonly { readonly tier: SkillModelTier; readonly model: string }[];
  readonly inconclusive: readonly SkillModelTier[];
} {
  const runnable: { readonly tier: SkillModelTier; readonly model: string }[] = [];
  const inconclusive: SkillModelTier[] = [];
  for (const tier of SKILL_MODEL_TIERS) {
    const model = tierModels[tier];
    if (model === null || caps.models[model]?.freeTier !== true) {
      inconclusive.push(tier);
    } else {
      runnable.push({ tier, model });
    }
  }
  return { runnable, inconclusive };
}

/**
 * Runs Skill Evaluations (`skills` campaign) under the shared live-gate:
 * resets Proving ground state before each attempt when a Proving ground is
 * attached, grades solely by oracle, and reports `skill-used` and unhelpful skills.
 */
export async function runSkillEvaluations(
  options: RunSkillEvaluationsOptions,
): Promise<SkillEvaluationsOutcome> {
  if (options.releaseGate === true) {
    const minimumTasks = options.minimumTasks ?? RELEASE_MINIMUM_TASKS;
    if (!Number.isInteger(minimumTasks) || minimumTasks < 1) {
      throw new EvalError(
        "invalid_document",
        `minimumTasks must be a positive integer, not ${minimumTasks}`,
      );
    }
    const taskCount = options.taskCount ?? 0;
    if (taskCount < minimumTasks) {
      throw new EvalError(
        "insufficient_sample_floor",
        `skills release gate requires at least ${minimumTasks} tasks (got ${taskCount}); release Evaluation gates fail closed below N = ${RELEASE_MINIMUM_TASKS}`,
      );
    }
  }
  const caps = options.caps ?? loadCapsTable();
  const maxBudgetUsd = options.maxBudgetUsdPerTrial ?? 2;
  const { runnable, inconclusive } = partitionTiers(options.tierModels, caps);
  const pg =
    options.provingGroundClient ??
    (options.provingGroundAddress !== undefined
      ? provingGround(options.provingGroundAddress)
      : undefined);

  const firstModel = runnable[0]?.model ?? "openai/gpt-5.4-nano";
  const plannedTrials =
    runnable.length === 0
      ? [{ model: firstModel, count: 0, maxInputTokens: 0, maxOutputTokens: 0 }]
      : runnable.map(({ model }) => ({
          model,
          count: options.products.length * options.agents.length * 2 * SKILL_EVAL_TRIALS,
          maxInputTokens: 6_000,
          maxOutputTokens: 2_000,
        }));

  const liveOutcome = await runLiveJob<{
    readonly comparisons: readonly SkillComparison[];
    readonly inconclusiveAll: boolean;
  }>({
    job: "skills",
    env: options.env,
    caps,
    writeLog: options.writeLog,
    trials: plannedTrials,
    execute: async (ctx) => {
      if (runnable.length === 0) {
        return { comparisons: [], inconclusiveAll: true };
      }

      const comparisons: SkillComparison[] = [];
      for (const product of options.products) {
        const target = SKILL_TARGETS[product];
        for (const agent of options.agents) {
          const agentEnv =
            agent === "claude-code"
              ? claudeCodeLiveEnv({
                  apiKey: ctx.apiKey,
                  gatewayBaseUrl: ctx.gateway,
                  maxBudgetUsd,
                })
              : codexLiveEnv({
                  apiKey: ctx.apiKey,
                  gatewayBaseUrl: ctx.gateway,
                });

          for (const { tier, model } of runnable) {
            let withVerified = 0;
            let withoutVerified = 0;
            let skillUsedCount = 0;

            for (const withSkills of [false, true]) {
              for (let trialIndex = 0; trialIndex < SKILL_EVAL_TRIALS; trialIndex += 1) {
                if (pg !== undefined) {
                  await pg.resetObservations();
                }
                const res = await options.runAgentTrial({
                  product: target.product,
                  executable: target.executable,
                  skillsDir: withSkills ? target.skillsDir : null,
                  agent,
                  tier,
                  model,
                  withSkills,
                  trialIndex,
                  env: agentEnv,
                });
                ctx.recordCall(res.dollars);
                if (withSkills) {
                  if (res.oracleVerified) {
                    withVerified += 1;
                  }
                  if (res.skillUsed) {
                    skillUsedCount += 1;
                  }
                } else if (res.oracleVerified) {
                  withoutVerified += 1;
                }
              }
            }

            const withSkillsRate = withVerified / SKILL_EVAL_TRIALS;
            const withoutSkillsRate = withoutVerified / SKILL_EVAL_TRIALS;
            comparisons.push({
              product: target.product,
              executable: target.executable,
              agent,
              tier,
              model,
              trialsPerVariant: SKILL_EVAL_TRIALS,
              withSkillsVerified: withVerified,
              withoutSkillsVerified: withoutVerified,
              withSkillsRate,
              withoutSkillsRate,
              liftPp: (withSkillsRate - withoutSkillsRate) * 100,
              skillUsedCount,
              skillUsedRate: skillUsedCount / SKILL_EVAL_TRIALS,
              helped: withSkillsRate > withoutSkillsRate,
            });
          }
        }
      }
      return { comparisons, inconclusiveAll: false };
    },
  });

  if (liveOutcome.status === "disabled") {
    return {
      status: "disabled",
      exitCode: 0,
      comparisons: [],
      unhelpfulSkills: [],
      inconclusiveTiers: inconclusive,
    };
  }
  if (liveOutcome.status === "inconclusive") {
    return {
      status: "inconclusive",
      exitCode: INCONCLUSIVE_EXIT_CODE,
      comparisons: [],
      unhelpfulSkills: [],
      inconclusiveTiers: inconclusive,
      reason: liveOutcome.reason,
    };
  }
  if (liveOutcome.status === "refused_over_cap" || liveOutcome.status === "stopped_at_limit") {
    return {
      status: "failed",
      exitCode: 1,
      comparisons: [],
      unhelpfulSkills: [],
      inconclusiveTiers: inconclusive,
      reason: liveOutcome.status,
    };
  }
  if (liveOutcome.value.inconclusiveAll) {
    return {
      status: "inconclusive",
      exitCode: INCONCLUSIVE_EXIT_CODE,
      comparisons: [],
      unhelpfulSkills: [],
      inconclusiveTiers: inconclusive,
      reason: "no target model tier has a Vercel AI Gateway free-tier model",
    };
  }

  const comparisons = liveOutcome.value.comparisons;
  const unhelpfulSkills = comparisons.filter((c) => !c.helped);
  return {
    status: "completed",
    exitCode: 0,
    comparisons,
    unhelpfulSkills,
    inconclusiveTiers: inconclusive,
  };
}

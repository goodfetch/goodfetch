// Standalone CLI for Goodfetch's AI and Skill Evaluations (`evals/`, ADR 0065;
// spec #4144, ticket #4176). Strictly separate from Layer 3 system benchmarks
// (`goodfetch-bench`).
//
// Usage:
//   node evals/src/cli.ts live-gate --job <job> [--models <m1,m2>] [--trials <n>]
//     [--max-input-tokens <n>] [--max-output-tokens <n>]
//   node evals/src/cli.ts provider-check [--junit <path>]
//   node evals/src/cli.ts eval-pr|eval-nightly|eval-weekly [--proving-ground <address>]
//   node evals/src/cli.ts skills [--proving-ground <address>]
import { parseArgs } from "node:util";
import { EvalError } from "./errors.ts";
import {
  EVALUATION_SIZES,
  runEvaluation,
  type EvaluationSize,
  type EvaluationTask,
} from "./evaluations.ts";
import { evaluateLiveGate, isLiveJobId, loadCapsTable, type PlannedTrial } from "./live-gate.ts";
import { checkM2ShamAA, checkM3SyntheticSpike, checkM4OrderSymmetry } from "./meta-checks.ts";
import {
  createGatewayTransport,
  discoverRecordings,
  loadModelsManifest,
  runProviderCheck,
} from "./provider-check.ts";
import { createPromptfooTrialRunner, runSkillEvaluations } from "./skill-evals.ts";

const usage = [
  "usage:",
  "  node evals/src/cli.ts live-gate --job <job> [--models <m1,m2>] [--trials <n>] [--max-input-tokens <n>] [--max-output-tokens <n>]",
  "  node evals/src/cli.ts provider-check [--junit <path>]",
  "  node evals/src/cli.ts eval-pr|eval-nightly|eval-weekly [--proving-ground <address>]",
  "  node evals/src/cli.ts skills [--proving-ground <address>]",
  "  node evals/src/cli.ts meta-checks",
  "",
].join("\n");

function parsePositiveInt(raw: string | undefined, fallback: number, flag: string): number {
  if (raw === undefined) {
    return fallback;
  }
  const value = Number(raw);
  if (!Number.isInteger(value) || value < 0) {
    throw new EvalError("invalid_document", `--${flag} must be a non-negative integer`);
  }
  return value;
}

function runLiveGateCommand(values: {
  readonly job?: string | undefined;
  readonly models?: string | undefined;
  readonly trials?: string | undefined;
  readonly "max-input-tokens"?: string | undefined;
  readonly "max-output-tokens"?: string | undefined;
}): number {
  const job = values.job;
  if (job === undefined || !isLiveJobId(job)) {
    process.stderr.write(usage);
    return 2;
  }
  const modelList = (values.models ?? "openai/gpt-5.4-nano")
    .split(",")
    .map((m) => m.trim())
    .filter((m) => m.length > 0);
  const count = parsePositiveInt(values.trials, 1, "trials");
  const maxInputTokens = parsePositiveInt(values["max-input-tokens"], 4_000, "max-input-tokens");
  const maxOutputTokens = parsePositiveInt(values["max-output-tokens"], 1_000, "max-output-tokens");
  const planned: PlannedTrial[] = modelList.map((model) => ({
    model,
    count,
    maxInputTokens,
    maxOutputTokens,
  }));

  const decision = evaluateLiveGate({
    job,
    trials: planned,
    writeLog: (line) => {
      if (!line.includes("disabled:")) {
        process.stderr.write(`${line}\n`);
      }
    },
  });

  if (decision.status === "disabled") {
    process.stdout.write(
      `${JSON.stringify({ job, status: "disabled", variable: decision.variable, calls: 0 })}\n`,
    );
    return 0;
  }
  if (decision.status === "inconclusive") {
    process.stdout.write(
      `${JSON.stringify({
        job,
        status: "inconclusive",
        reason: "model_not_in_free_tier",
        nonFreeTierModels: decision.estimate.nonFreeTierModels,
      })}\n`,
    );
    return decision.exitCode;
  }
  if (decision.status === "refused_over_cap") {
    process.stdout.write(
      `${JSON.stringify({
        job,
        status: "refused_over_cap",
        worstCaseUsd: decision.estimate.worstCaseUsd,
        capUsd: decision.estimate.capUsd,
      })}\n`,
    );
    return 1;
  }
  process.stdout.write(
    `${JSON.stringify({
      job,
      status: "ready",
      worstCaseUsd: decision.estimate.worstCaseUsd,
      capUsd: decision.estimate.capUsd,
      trials: decision.estimate.totalTrials,
      models: decision.estimate.models,
    })}\n`,
  );
  return 0;
}

function isEvaluationSize(value: string | undefined): value is EvaluationSize {
  return value === "eval-pr" || value === "eval-nightly" || value === "eval-weekly";
}

function defaultTasksForSize(size: EvaluationSize): readonly EvaluationTask[] {
  const split = EVALUATION_SIZES[size].seedSplit;
  const baseSeed = split === "development" ? 100 : 900;
  return [
    {
      id: `${size}-plans-and-repair`,
      capability: "plans-and-repair",
      seedSplit: split,
      seed: baseSeed + 1,
    },
    { id: `${size}-extraction`, capability: "extraction", seedSplit: split, seed: baseSeed + 2 },
  ];
}

/** Optional dependency-injection hooks for testing `runCli` without mutating globals. */
export interface RunCliOptions {
  readonly env?: Readonly<Record<string, string | undefined>> | undefined;
  readonly writeStdout?: ((chunk: string) => void) | undefined;
  readonly writeStderr?: ((chunk: string) => void) | undefined;
}

export async function runCli(
  argv: readonly string[],
  options: RunCliOptions = {},
): Promise<number> {
  const env = options.env ?? process.env;
  const writeStdout = options.writeStdout ?? ((chunk: string) => process.stdout.write(chunk));
  const writeStderr = options.writeStderr ?? ((chunk: string) => process.stderr.write(chunk));
  const { values, positionals } = parseArgs({
    args: [...argv],
    allowPositionals: true,
    options: {
      "proving-ground": { type: "string" },
      job: { type: "string" },
      models: { type: "string" },
      trials: { type: "string" },
      "max-input-tokens": { type: "string" },
      "max-output-tokens": { type: "string" },
      junit: { type: "string" },
    },
  });
  const [command] = positionals;
  try {
    if (command === "live-gate") {
      return runLiveGateCommand(values);
    }
    if (command === "provider-check") {
      const caps = loadCapsTable();
      const apiKey = env[caps.apiKeyEnv]?.trim() ?? "";
      const transport = createGatewayTransport(caps.gateway, apiKey);
      const outcome = await runProviderCheck({
        env,
        recordings: discoverRecordings(),
        manifestModels: loadModelsManifest(),
        junitPath: values.junit,
        sendExchange: transport.sendExchange,
        listModels: transport.listModels,
      });
      writeStdout(`${JSON.stringify(outcome)}\n`);
      return outcome.exitCode;
    }
    if (isEvaluationSize(command)) {
      const caps = loadCapsTable();
      const outcome = await runEvaluation({
        size: command,
        env,
        tasks: defaultTasksForSize(command),
        provingGroundAddress: values["proving-ground"],
        provenance: {
          commit: env["GITHUB_SHA"] ?? "HEAD",
          gateway: caps.gateway,
          providerFingerprint: null,
          localServerVersion: null,
          localModelDigest: null,
          seed: EVALUATION_SIZES[command].seedSplit === "development" ? 100 : 900,
          promptSnapshotHashes: {},
        },
        runTrial: async () => {
          // Explicit unwired error rather than unconditional `oracle_refused` (P0 bug H).
          throw new EvalError(
            "adapter_not_wired",
            `live ${command} trial runner is not wired in CLI mode; supply a trial runner via runEvaluation()`,
          );
        },
      });
      writeStdout(`${JSON.stringify(outcome)}\n`);
      return outcome.exitCode;
    }
    if (command === "skills") {
      // `createPromptfooTrialRunner` owns the per-attempt `/observations/reset` call,
      // so `runSkillEvaluations` omits `provingGroundAddress` to avoid double-resetting.
      const outcome = await runSkillEvaluations({
        env,
        products: ["collie", "foxhound"],
        agents: ["claude-code", "codex"],
        tierModels: { small: "openai/gpt-5.4-nano", mid: null, large: "openai/gpt-5.2" },
        runAgentTrial: createPromptfooTrialRunner({
          provingGroundAddress: values["proving-ground"],
        }),
      });
      writeStdout(`${JSON.stringify(outcome)}\n`);
      return outcome.exitCode;
    }
    if (command === "meta-checks") {
      const checks = [checkM2ShamAA(), checkM3SyntheticSpike(), checkM4OrderSymmetry()];
      const passed = checks.every((check) => check.passed);
      writeStdout(`${JSON.stringify({ passed, checks })}\n`);
      return passed ? 0 : 1;
    }
    writeStderr(usage);
    return 2;
  } catch (error) {
    if (error instanceof EvalError) {
      writeStderr(`error[${error.code}]: ${error.message}\n`);
      return 1;
    }
    throw error;
  }
}

const isEntrypoint =
  process.argv[1] !== undefined &&
  (process.argv[1].endsWith("/cli.ts") || process.argv[1].endsWith("\\cli.ts"));
if (isEntrypoint) {
  process.exitCode = await runCli(process.argv.slice(2));
}

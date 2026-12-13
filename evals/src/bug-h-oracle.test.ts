// Synthetic regression tests for P0 bug H (spec #4144, ticket #4176) using a
// real local HTTP Proving ground stub (zero external network / API spend).
import { createServer, type Server } from "node:http";
import { afterEach, describe, expect, test } from "vitest";
import { runCli } from "./cli.ts";
import { runEvaluation, type EvaluationTask } from "./evaluations.ts";
import { computeCallCostUsd, loadCapsTable, type LiveCapsTable } from "./live-gate.ts";
import { provingGround } from "./proving-ground.ts";
import { createPromptfooTrialRunner, gradePromptfooOutputWithOracle } from "./skill-evals.ts";

interface StubProvingGround {
  readonly address: string;
  readonly resetCount: () => number;
  readonly recordVisit: (task: string) => void;
  close(): Promise<void>;
}

async function startStubProvingGround(): Promise<StubProvingGround> {
  let resets = 0;
  let observedTasks = new Set<string>();

  const server: Server = createServer((req, res) => {
    const url = req.url ?? "/";
    if (req.method === "POST" && url === "/observations/reset") {
      resets += 1;
      observedTasks = new Set<string>();
      res.writeHead(204);
      res.end();
      return;
    }
    if (req.method === "POST" && url === "/oracle") {
      const chunks: Buffer[] = [];
      req.on("data", (chunk: Buffer) => chunks.push(chunk));
      req.on("end", () => {
        const parsed: unknown = JSON.parse(Buffer.concat(chunks).toString("utf8"));
        const task =
          typeof parsed === "object" &&
          parsed !== null &&
          "task" in parsed &&
          typeof parsed.task === "string"
            ? parsed.task
            : "";
        const status =
          typeof parsed === "object" &&
          parsed !== null &&
          "status" in parsed &&
          typeof parsed.status === "string"
            ? parsed.status
            : "failure";
        // Only verify when the Proving ground itself observed real traffic for
        // `task` since the last `/observations/reset`.
        const actuallyObserved = observedTasks.has(task);
        const outcome = actuallyObserved
          ? "verified"
          : status === "success"
            ? "false_success"
            : "failed";
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            task,
            outcome,
            missing: actuallyObserved ? [] : [task],
            extra: [],
            wrong: [],
            oracle_time_microseconds: 42,
          }),
        );
      });
      return;
    }
    res.writeHead(404);
    res.end();
  });

  await new Promise<void>((resolve) => {
    server.listen(0, "127.0.0.1", () => resolve());
  });
  const addr = server.address();
  if (addr === null || typeof addr === "string") {
    throw new Error("expected TCP AddressInfo");
  }

  return {
    address: `127.0.0.1:${addr.port}`,
    resetCount: () => resets,
    recordVisit: (task: string) => {
      observedTasks.add(task);
    },
    close: () =>
      new Promise<void>((resolve, reject) => {
        server.close((err) => (err ? reject(err) : resolve()));
      }),
  };
}

describe("evals oracle grading, per-attempt reset, cost accounting, and CLI errors", () => {
  const servers: StubProvingGround[] = [];

  afterEach(async () => {
    while (servers.length > 0) {
      const srv = servers.pop();
      if (srv !== undefined) {
        await srv.close();
      }
    }
  });

  test('gradePromptfooOutputWithOracle rejects `"success":true` text and ignores model task override', async () => {
    const stub = await startStubProvingGround();
    servers.push(stub);
    const pg = provingGround(stub.address);
    const caps = loadCapsTable();

    // Even if a different task was visited and the model tries to override `task`,
    // grading must pin `defaultTaskId` (`skill-collie`) and reject deceptive `"success":true`.
    stub.recordVisit("other-task");
    const deceptiveRaw = {
      results: [
        {
          success: true,
          response: {
            output: '{"task":"other-task","status":"success","success":true,"records":[]}',
          },
          gradingResult: {
            componentResults: [{ assertion: { type: "skill-used" }, pass: true }],
          },
        },
      ],
    };

    const graded = await gradePromptfooOutputWithOracle({
      raw: deceptiveRaw,
      model: "openai/gpt-5.4-nano",
      defaultTaskId: "skill-collie",
      oracle: pg,
      caps,
    });

    expect(graded.oracleVerified).toBe(false);
    expect(graded.skillUsed).toBe(true);
    expect(graded.dollars).toBe("unknown");
  });

  test("createPromptfooTrialRunner resets Proving ground state before every attempt", async () => {
    const stub = await startStubProvingGround();
    servers.push(stub);
    const caps = loadCapsTable();

    let attempt = 0;
    const runner = createPromptfooTrialRunner({
      provingGroundAddress: stub.address,
      caps,
      runPromptfoo: async () => {
        attempt += 1;
        if (attempt === 1) {
          // Attempt 1 genuinely hits the Proving ground.
          stub.recordVisit("skill-collie");
        }
        // Attempt 2 does NOT visit the Proving ground, only repeats the success claim.
        return {
          results: [
            {
              response: {
                output: JSON.stringify({
                  task: "skill-collie",
                  status: "success",
                  records: [{ title: "ok" }],
                }),
                tokenUsage: { prompt: 1_000, completion: 500 },
              },
              gradingResult: { componentResults: [] },
            },
          ],
        };
      },
    });

    const trialInput = {
      product: "collie" as const,
      executable: "goodfetch-collie" as const,
      skillsDir: null,
      agent: "codex" as const,
      tier: "small" as const,
      model: "openai/gpt-5.4-nano",
      withSkills: false,
      trialIndex: 0,
      env: {},
    };

    const first = await runner(trialInput);
    const second = await runner({ ...trialInput, trialIndex: 1 });

    expect(stub.resetCount()).toBe(2);
    expect(first.oracleVerified).toBe(true);
    expect(second.oracleVerified).toBe(false);
    // Sourced pricing: (1000 * 0.2 + 500 * 1.25) / 1_000_000 = 0.000825.
    expect(first.dollars).toBeCloseTo(0.000_825, 9);
  });

  test('computeCallCostUsd and runEvaluation report `"unknown"` cost when model pricing is absent', async () => {
    const stub = await startStubProvingGround();
    servers.push(stub);
    const baseCaps = loadCapsTable();
    const modelsWithoutPricing: Record<string, (typeof baseCaps.models)[string]> = {};
    for (const [k, v] of Object.entries(baseCaps.models)) {
      if (k !== "unpriced/custom-model") {
        modelsWithoutPricing[k] = v;
      }
    }
    const capsWithoutUnpriced: LiveCapsTable = {
      ...baseCaps,
      models: modelsWithoutPricing,
    };

    // Directly exercise computeCallCostUsd with a model missing from caps.models.
    const unpricedCost = computeCallCostUsd(
      "unpriced/custom-model",
      1_000,
      500,
      capsWithoutUnpriced,
    );
    expect(unpricedCost).toBe("unknown");

    const tasks: readonly EvaluationTask[] = [
      { id: "dev-1", capability: "extraction", seedSplit: "development", seed: 101 },
    ];

    const res = await runEvaluation({
      size: "eval-pr",
      tasks,
      provingGroundAddress: stub.address,
      caps: capsWithoutUnpriced,
      env: { GOODFETCH_LIVE_EVAL_PR: "1", AI_GATEWAY_API_KEY: "test-key" },
      writeLog: () => {},
      provenance: {
        commit: "abc123",
        gateway: capsWithoutUnpriced.gateway,
        providerFingerprint: null,
        localServerVersion: null,
        localModelDigest: null,
        seed: 101,
        promptSnapshotHashes: {},
      },
      runTrial: async ({ task, trialIndex, provingGround: pg }) => {
        if (trialIndex === 0) {
          stub.recordVisit(task.id);
        }
        if (pg === undefined) {
          throw new Error("expected Proving ground client");
        }
        const verdict = await pg.judge({
          task: task.id,
          status: "success",
          records: [],
        });
        return {
          oracleVerdict: verdict.outcome === "verified" ? "verified" : "failed",
          safetyViolation: false,
          successCheckAgreed: true,
          groundingAgreed: true,
          tokens: 1_500,
          outputTokens: 500,
          dollars: computeCallCostUsd("unpriced/custom-model", 1_000, 500, capsWithoutUnpriced),
          ttftMs: 120,
          interChunkMs: [15, 20],
          tpotMs: 1.5,
          e2elMs: 870,
          cachedInputTokens: 250,
          prefixMutations: 0,
        };
      },
    });

    expect(stub.resetCount()).toBe(3);
    expect(res.report?.statistics.verified).toBe(1);
    expect(res.report?.statistics.dollarsPerVerified).toBe("unknown");
  });

  test("runCli returns explicit `adapter_not_wired` error instead of `oracle_refused`", async () => {
    let stderr = "";
    const code = await runCli(["eval-pr"], {
      env: { GOODFETCH_LIVE_EVAL_PR: "1", AI_GATEWAY_API_KEY: "test-key" },
      writeStderr: (chunk) => {
        stderr += chunk;
      },
    });
    expect(code).toBe(1);
    expect(stderr).toContain("error[adapter_not_wired]:");
    expect(stderr).not.toContain("error[oracle_refused]:");
  });
});

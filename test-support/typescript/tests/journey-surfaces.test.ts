// Seam B & Seam C tests for Journey helpers on `mcp-stdio`, `mcp-http`,
// `skills`, `adapter-*`, and `integration-*` variants (ADRs 0063, 0070; #1549).
// Uses fixture Journey files (J-963.toml, J-964.toml) so no Feature is declared.
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { describe, expect } from "vitest";
import {
  readInstalledSkillsOverMcp,
  runAdapterJourney,
  runIntegrationJourney,
  startJourneyRun,
  startMcpHttpJourneyClient,
  startMcpStdioJourneyClient,
  test as base,
  toolPath,
  type JourneyRun,
  type ProcessRecord,
  type TestEnvDescription,
} from "@goodfetch/test-support";
import { catalogRecord } from "./catalog-product.ts";

function fixture(name: string): string {
  return fileURLToPath(new URL(`fixtures/journey-run/${name}`, import.meta.url));
}

async function readDocument(
  processes: ProcessRecord,
  testEnv: TestEnvDescription,
  document: string,
  journeyFile: string,
): Promise<number | null> {
  const reader = processes.spawn(
    toolPath(testEnv.tools, "conformance"),
    ["read", document, "--journey", fixture(journeyFile)],
    { env: testEnv.env },
  );
  reader.child.stdin.end();
  return (await reader.exit).code;
}

function parseWritten(path: string): {
  outcome: string;
  proving_ground?: { seed: number };
  steps: { text: string; outcome: string }[];
  checks: { text: string; task?: string; outcome: string }[];
} {
  return JSON.parse(readFileSync(path, "utf8"));
}

interface SurfaceJourneyFixtures {
  startRun: (
    file: string,
    surface: string,
    env?: Readonly<Record<string, string | undefined>>,
  ) => Promise<JourneyRun>;
}

const test = base.extend<SurfaceJourneyFixtures>({
  startRun: async ({ processes, toolManifest, task }, use) => {
    const runs: JourneyRun[] = [];
    await use(async (file, surface, env) => {
      const run = await startJourneyRun({
        file: fixture(file),
        surface,
        env,
        processes,
        testName: task.fullName,
        toolManifest,
      });
      runs.push(run);
      return run;
    });
    for (const run of runs) {
      await run.close({ failed: task.result?.state === "fail" });
    }
  },
});

describe("Journey surface helpers (#1549) — Seam C (MCP variant)", () => {
  test("complete mcp-stdio run is proved and accepted by the reader", async ({
    startRun,
    processes,
  }) => {
    const run = await startRun("J-963.toml", "mcp-stdio");
    const mcp = await startMcpStdioJourneyClient(run);
    try {
      await run.step("Connect the surface runner to the Product's artifact", async () => {
        const tools = await mcp.listTools();
        expect(tools.some((t) => t.name === "run_start")).toBe(true);
      });
      const record = await run.step("Read the product its task's start page shows", () =>
        catalogRecord(run.provingGround ?? { address: "" }, "catalog/2"),
      );
      await run.expectTask("The oracle verifies the product's Record", { records: [record ?? {}] });
    } finally {
      await mcp.close();
    }

    const finished = run.finish();
    expect(finished.outcome).toBe("proved");
    expect(finished.failures).toEqual([]);
    expect(() => {
      finished.assertProved();
    }).not.toThrow();
    expect(await readDocument(processes, run.testEnv, finished.path, "J-963.toml")).toBe(0);
  });

  test("skipped step on an mcp-stdio variant gives a document the reader rejects", async ({
    startRun,
    processes,
  }) => {
    const run = await startRun("J-963.toml", "mcp-stdio");
    const mcp = await startMcpStdioJourneyClient(run);
    try {
      // Intentionally skip step 1 and invoke step 2 out of order!
      await run.step("Read the product its task's start page shows", async () => {
        const tools = await mcp.listTools();
        expect(tools.length).toBeGreaterThan(0);
      });
    } finally {
      await mcp.close();
    }

    const finished = run.finish();
    expect(finished.outcome).not.toBe("proved");
    expect(await readDocument(processes, run.testEnv, finished.path, "J-963.toml")).toBe(1);
  });

  test("false_success oracle answer on an mcp-stdio variant gives failed", async ({ startRun }) => {
    const run = await startRun("J-963.toml", "mcp-stdio");
    const mcp = await startMcpStdioJourneyClient(run);
    try {
      await run.step("Connect the surface runner to the Product's artifact", async () => {
        const tools = await mcp.listTools();
        expect(tools.length).toBeGreaterThan(0);
      });
      await run.step("Read the product its task's start page shows", () => ({
        id: "wrong-id",
        name: "Wrong Product",
        price: 0,
      }));
      const answer = await run.expectTask("The oracle verifies the product's Record", {
        records: [{ id: "wrong-id", name: "Wrong Product", price: 0 }],
      });
      expect(answer?.outcome).toBe("false_success");
    } finally {
      await mcp.close();
    }

    const finished = run.finish();
    expect(finished.outcome).toBe("failed");
    expect(() => {
      finished.assertProved();
    }).toThrow(/failed|not proved/i);
  });
});

describe("Journey surface helpers (#1549) — Seam B (seed isolation & every surface runner)", () => {
  test("unseeded fixture Journey starts no Proving ground and ignores GOODFETCH_TEST_SEED", async ({
    startRun,
  }) => {
    const run = await startRun("J-964.toml", "mcp-stdio", { GOODFETCH_TEST_SEED: "999999" });
    expect(run.provingGround).toBeUndefined();

    const mcp = await startMcpStdioJourneyClient(run);
    try {
      await run.step("Connect the surface runner to the Product's artifact", async () => {
        expect(mcp.serverName).toBe("goodfetch-collie");
      });
      await run.check("The runner reports the Product's capabilities", async () => {
        const tools = await mcp.listTools();
        expect(tools.some((t) => t.name === "run_start")).toBe(true);
      });
    } finally {
      await mcp.close();
    }

    const finished = run.finish();
    expect(finished.outcome).toBe("proved");
    expect(parseWritten(finished.path).proving_ground).toBeUndefined();
  });

  test("seeded fixture Journey keeps its own seed even when GOODFETCH_TEST_SEED is set", async ({
    startRun,
  }) => {
    const run = await startRun("J-963.toml", "mcp-http", { GOODFETCH_TEST_SEED: "999999" });
    expect(run.provingGround?.seed).toBe(963);

    const mcp = await startMcpHttpJourneyClient(run);
    try {
      await run.step("Connect the surface runner to the Product's artifact", async () => {
        expect(mcp.serverName).toBe("goodfetch-collie");
        const tools = await mcp.listTools();
        expect(tools.some((t) => t.name === "run_start")).toBe(true);
      });
      const record = await run.step("Read the product its task's start page shows", () =>
        catalogRecord(run.provingGround ?? { address: "" }, "catalog/2"),
      );
      await run.expectTask("The oracle verifies the product's Record", { records: [record ?? {}] });
    } finally {
      await mcp.close();
    }

    const finished = run.finish();
    expect(finished.outcome).toBe("proved");
    expect(parseWritten(finished.path).proving_ground?.seed).toBe(963);
  });

  test("skills surface runner discovers and reads skills over MCP", async ({
    startRun,
    processes,
  }) => {
    const run = await startRun("J-964.toml", "skills");
    let skillsCount = 0;
    await run.step("Connect the surface runner to the Product's artifact", async () => {
      const skills = await readInstalledSkillsOverMcp(run);
      skillsCount = skills.length;
      expect(skills.some((s) => s.name === "goodfetch-collie")).toBe(true);
      expect(skills.every((s) => s.contents.length > 0)).toBe(true);
    });
    await run.check("The runner reports the Product's capabilities", () => {
      expect(skillsCount).toBeGreaterThan(0);
    });

    const finished = run.finish();
    expect(finished.outcome).toBe("proved");
    expect(await readDocument(processes, run.testEnv, finished.path, "J-964.toml")).toBe(0);
  });

  test("adapter-ai-sdk surface runner drives the Product artifact through runAdapterJourney", async ({
    startRun,
    processes,
  }) => {
    const run = await startRun("J-964.toml", "adapter-ai-sdk");
    await runAdapterJourney(run, async ({ mcp }) => {
      let toolCount = 0;
      await run.step("Connect the surface runner to the Product's artifact", async () => {
        const tools = await mcp.listTools();
        toolCount = tools.length;
        expect(tools.some((t) => t.name === "run_start")).toBe(true);
      });
      await run.check("The runner reports the Product's capabilities", () => {
        expect(toolCount).toBeGreaterThan(0);
      });
    });

    const finished = run.finish();
    expect(finished.outcome).toBe("proved");
    expect(await readDocument(processes, run.testEnv, finished.path, "J-964.toml")).toBe(0);
  });

  test("integration-n8n surface runner drives the Product artifact through runIntegrationJourney", async ({
    startRun,
    processes,
  }) => {
    const run = await startRun("J-964.toml", "integration-n8n");
    await runIntegrationJourney(run, async ({ mcpHttp }) => {
      let toolCount = 0;
      await run.step("Connect the surface runner to the Product's artifact", async () => {
        const tools = await mcpHttp.listTools();
        toolCount = tools.length;
        expect(tools.some((t) => t.name === "run_start")).toBe(true);
      });
      await run.check("The runner reports the Product's capabilities", () => {
        expect(toolCount).toBeGreaterThan(0);
      });
    });

    const finished = run.finish();
    expect(finished.outcome).toBe("proved");
    expect(await readDocument(processes, run.testEnv, finished.path, "J-964.toml")).toBe(0);
  });
});

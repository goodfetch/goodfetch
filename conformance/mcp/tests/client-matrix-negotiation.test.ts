// MCP TypeScript client matrix tests — negotiation edge cases and failure-catching proofs
// (ADR 0070, #416, #4382).
import { taskStartUrl, test, toolPath } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import {
  type MatrixCell,
  MatrixCellError,
  StrictStdoutError,
  checkStrictStdioChild,
  runHttpNegotiationCases,
  runTsMatrixCell,
} from "../src/matrix-runner.ts";
import { MATRIX_SEED } from "./client-matrix-helpers.ts";

describe("MCP TypeScript client matrix (#416)", { tags: ["hermetic"] }, () => {
  test.override("provingGroundSeed", MATRIX_SEED);

  test(
    "negotiation edge cases: unsupported older, unknown newer, and 2026-07-28 missing/stale _meta",
    { tags: ["story:11-233"] },
    async ({ testEnv }) => {
      const report = await runHttpNegotiationCases(toolPath(testEnv.tools, "collie"));
      expect(report.unsupportedOlderReplyVersion).toBe("2025-11-25");
      expect(report.unknownNewerReplyVersion).toBe("2025-11-25");
      expect(report.missingMetaRejected).toBe(true);
      expect(report.staleMetaRejected).toBe(true);
    },
  );

  test("runHttpNegotiationCases fails on a broken HTTP server binary", async () => {
    await expect(
      runHttpNegotiationCases(process.execPath, ["-e", "process.stdout.write('bad json\\n')"]),
    ).rejects.toThrow(/invalid HTTP startup JSON|exited early/);
  });

  test("catches non-JSON-RPC stdout on bad stdio server (StrictStdout)", async () => {
    await expect(
      checkStrictStdioChild(
        process.execPath,
        ["-e", "process.stdout.write('stray log line on stdout\\n')"],
        {},
      ),
    ).rejects.toThrow(StrictStdoutError);
  });

  test("stdio cell failure names client, transport, and revision on bad binary", async ({
    provingGround,
  }) => {
    const cell: MatrixCell = {
      client: "typescript-v2",
      transport: "stdio",
      revision: "2026-07-28",
    };
    const url = await taskStartUrl(provingGround, "catalog/2");
    await expect(
      runTsMatrixCell(cell, {
        binary: process.execPath,
        baseArgs: ["-e", "process.stdout.write('not jsonrpc\\n')"],
        provingGround: {
          url,
          resolve: {},
          privateRanges: [],
          countObservations: async () => 0,
        },
      }),
    ).rejects.toSatisfy(
      (err: unknown) =>
        err instanceof MatrixCellError &&
        err.message.includes("typescript-v2") &&
        err.message.includes("stdio") &&
        err.message.includes("2026-07-28"),
    );
  });

  test("http cell failure names client, transport, and revision on bad binary", async ({
    provingGround,
  }) => {
    const cell: MatrixCell = {
      client: "typescript-v1",
      transport: "http",
      revision: "2025-11-25",
    };
    const url = await taskStartUrl(provingGround, "catalog/2");
    await expect(
      runTsMatrixCell(cell, {
        binary: process.execPath,
        baseArgs: ["-e", "process.stdout.write('not json\\n')"],
        provingGround: {
          url,
          resolve: {},
          privateRanges: [],
          countObservations: async () => 0,
        },
      }),
    ).rejects.toSatisfy(
      (err: unknown) =>
        err instanceof MatrixCellError &&
        err.message.includes("typescript-v1") &&
        err.message.includes("http") &&
        err.message.includes("2025-11-25"),
    );
  });
});

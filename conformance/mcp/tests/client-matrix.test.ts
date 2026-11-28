// MCP TypeScript client matrix tests (ADR 0070, ticket #416):
// covers `@modelcontextprotocol/sdk` (v1) and `@modelcontextprotocol/client` (v2)
// over stdio (through `StrictStdout`) and Streamable HTTP against `goodfetch-collie mcp`
// and the local Proving ground, plus negotiation edge cases and failure-catching proofs.
import { provingGroundObservations, taskStartUrl, test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import {
  type MatrixCell,
  MatrixCellError,
  StrictStdoutError,
  checkStrictStdioChild,
  runHttpNegotiationCases,
  runTsMatrixCell,
} from "../src/matrix-runner.ts";

const MATRIX_SEED = 416;

const TS_CELLS: readonly MatrixCell[] = [
  { client: "typescript-v1", transport: "stdio", revision: "2025-03-26" },
  { client: "typescript-v1", transport: "http", revision: "2025-03-26" },
  { client: "typescript-v1", transport: "stdio", revision: "2025-06-18" },
  { client: "typescript-v1", transport: "http", revision: "2025-06-18" },
  { client: "typescript-v1", transport: "stdio", revision: "2025-11-25" },
  { client: "typescript-v1", transport: "http", revision: "2025-11-25" },
  { client: "typescript-v2", transport: "stdio", revision: "2025-11-25" },
  { client: "typescript-v2", transport: "http", revision: "2025-11-25" },
  { client: "typescript-v2", transport: "stdio", revision: "2026-07-28" },
  { client: "typescript-v2", transport: "http", revision: "2026-07-28" },
];

describe("MCP TypeScript client matrix (#416)", () => {
  test.override("provingGroundSeed", MATRIX_SEED);

  for (const cell of TS_CELLS) {
    test(`${cell.client} / ${cell.transport} / ${cell.revision}`, async ({ provingGround }) => {
      const url = await taskStartUrl(provingGround, "catalog/2");
      const resolve = Object.fromEntries(
        Object.entries(provingGround.resolve).map(([host, addr]) => [host, [addr]]),
      );
      const result = await runTsMatrixCell(cell, {
        provingGround: {
          url,
          resolve,
          privateRanges: Object.keys(provingGround.resolve),
          countObservations: async () =>
            (await provingGroundObservations(provingGround)).requests.length,
        },
      });

      expect(result.negotiatedVersion).toBe(cell.revision);
      expect(result.toolCount).toBeGreaterThan(0);
      expect(result.cancelledCleanly).toBe(true);
      expect(result.docsPreview).toContain("Goodfetch Collie");
    });
  }

  test("negotiation edge cases: unsupported older, unknown newer, and 2026-07-28 missing/stale _meta", async () => {
    const report = await runHttpNegotiationCases();
    expect(report.unsupportedOlderReplyVersion).toBe("2025-11-25");
    expect(report.unknownNewerReplyVersion).toBe("2025-11-25");
    expect(report.missingMetaRejected).toBe(true);
    expect(report.staleMetaRejected).toBe(true);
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

  test("cell failure names client, transport, and revision on bad binary", async ({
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
});

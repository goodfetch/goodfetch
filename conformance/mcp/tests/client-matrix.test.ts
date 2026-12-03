// MCP TypeScript client matrix tests (ADR 0070, ticket #416):
// covers `@modelcontextprotocol/sdk` (v1) and `@modelcontextprotocol/client` (v2)
// over stdio (through `StrictStdout`) and Streamable HTTP against `goodfetch-collie mcp`
// and the local Proving ground, plus negotiation edge cases and failure-catching proofs.
import fs from "node:fs";
import path from "node:path";
import { provingGroundObservations, taskStartUrl, test, toolPath } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import {
  type MatrixCell,
  MatrixCellError,
  REPO_ROOT,
  StrictStdoutError,
  checkStrictStdioChild,
  runHttpNegotiationCases,
  runTsMatrixCell,
} from "../src/matrix-runner.ts";

const MATRIX_SEED = 416;

function readTsMatrixCells(): readonly MatrixCell[] {
  const raw = fs.readFileSync(path.join(REPO_ROOT, "conformance/mcp/matrix.toml"), "utf8");
  const cells: MatrixCell[] = [];
  for (const block of raw.split("[[cell]]").slice(1)) {
    const rev = /revision\s*=\s*"([^"]+)"/.exec(block)?.[1];
    const client = /client\s*=\s*"([^"]+)"/.exec(block)?.[1];
    const transport = /transport\s*=\s*"([^"]+)"/.exec(block)?.[1];
    if (
      (client === "typescript-v1" || client === "typescript-v2") &&
      (transport === "stdio" || transport === "http") &&
      (rev === "2025-03-26" || rev === "2025-06-18" || rev === "2025-11-25" || rev === "2026-07-28")
    ) {
      cells.push({ client, transport, revision: rev });
    }
  }
  if (cells.length === 0) {
    throw new Error("no TypeScript cells parsed from conformance/mcp/matrix.toml");
  }
  return cells;
}

const TS_CELLS: readonly MatrixCell[] = readTsMatrixCells();

describe("MCP TypeScript client matrix (#416)", { tags: ["hermetic"] }, () => {
  test.override("provingGroundSeed", MATRIX_SEED);

  for (const cell of TS_CELLS) {
    // ADR 0070 (#1369): Pre-merge runs the newest revision with TypeScript v2
    // over both transports on Linux; Release runs every cell on Linux and the
    // stdio cells on every OS. Evaluate skip conditions before fixture setup so
    // skipped cells do not spawn TestEnv + ProvingGround subprocesses.
    const suite = process.env["GOODFETCH_TEST_SUITE"];
    const skipped =
      (suite === "pre-merge" &&
        (process.platform !== "linux" ||
          cell.client !== "typescript-v2" ||
          cell.revision !== "2026-07-28")) ||
      (process.platform !== "linux" && cell.transport !== "stdio");
    if (skipped) {
      test(
        `${cell.client} / ${cell.transport} / ${cell.revision}`,
        { tags: ["story:11-233"] },
        () => {},
      );
    } else {
      test(
        `${cell.client} / ${cell.transport} / ${cell.revision}`,
        { tags: ["story:11-233"] },
        async ({ provingGround, testEnv }) => {
          const url = await taskStartUrl(provingGround, "catalog/2");
          const resolve = Object.fromEntries(
            Object.entries(provingGround.resolve).map(([host, addr]) => [host, [addr]]),
          );
          const result = await runTsMatrixCell(cell, {
            binary: toolPath(testEnv.tools, "collie"),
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
        },
      );
    }
  }

  // Covers: story:11-1134, mcp-profile:crawl
  const foxhoundCells: readonly MatrixCell[] = [
    { client: "typescript-v1", transport: "stdio", revision: "2025-11-25" },
    { client: "typescript-v1", transport: "http", revision: "2025-11-25" },
    { client: "typescript-v2", transport: "stdio", revision: "2025-11-25" },
    { client: "typescript-v2", transport: "http", revision: "2025-11-25" },
    { client: "typescript-v2", transport: "stdio", revision: "2026-07-28" },
    { client: "typescript-v2", transport: "http", revision: "2026-07-28" },
  ];
  for (const cell of foxhoundCells) {
    test(`goodfetch-foxhound / ${cell.client} / ${cell.transport} / ${cell.revision}`, async ({
      provingGround,
      testEnv,
    }) => {
      const url = await taskStartUrl(provingGround, "catalog/2");
      const resolve = Object.fromEntries(
        Object.entries(provingGround.resolve).map(([host, addr]) => [host, [addr]]),
      );
      const result = await runTsMatrixCell(cell, {
        binary: toolPath(testEnv.tools, "foxhound"),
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
      expect(result.docsPreview).toContain("Goodfetch Foxhound");
    });
  }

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

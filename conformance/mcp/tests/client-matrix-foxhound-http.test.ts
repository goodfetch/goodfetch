// MCP TypeScript client matrix tests — Foxhound over Streamable HTTP (ADR 0070, #416, #4382).
// Covers: story:11-1134, mcp-profile:crawl
import { test, toolPath } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import { runTsMatrixCell } from "../src/matrix-runner.ts";
import {
  buildProvingGroundOptions,
  foxhoundMatrixCells,
  MATRIX_SEED,
} from "./client-matrix-helpers.ts";

const FOXHOUND_HTTP_CELLS = foxhoundMatrixCells("http");

describe("MCP TypeScript client matrix (#416)", { tags: ["hermetic"] }, () => {
  test.override("provingGroundSeed", MATRIX_SEED);

  // Covers: story:11-1134, mcp-profile:crawl
  for (const cell of FOXHOUND_HTTP_CELLS) {
    test(`goodfetch-foxhound / ${cell.client} / ${cell.transport} / ${cell.revision}`, async ({
      provingGround,
      testEnv,
    }) => {
      const result = await runTsMatrixCell(cell, {
        binary: toolPath(testEnv.tools, "foxhound"),
        provingGround: await buildProvingGroundOptions(provingGround),
      });

      expect(result.negotiatedVersion).toBe(cell.revision);
      expect(result.toolCount).toBeGreaterThan(0);
      expect(result.cancelledCleanly).toBe(true);
      expect(result.docsPreview).toContain("Goodfetch Foxhound");
    });
  }
});

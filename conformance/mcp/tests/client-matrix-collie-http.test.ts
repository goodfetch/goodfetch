// MCP TypeScript client matrix tests — Collie over Streamable HTTP (ADR 0070, #416, #4382).
import { test, toolPath } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import { runTsMatrixCell } from "../src/matrix-runner.ts";
import {
  buildProvingGroundOptions,
  isCollieCellSkipped,
  MATRIX_SEED,
  readTsMatrixCells,
} from "./client-matrix-helpers.ts";

const COLLIE_HTTP_CELLS = readTsMatrixCells("http");

describe("MCP TypeScript client matrix (#416)", { tags: ["hermetic"] }, () => {
  test.override("provingGroundSeed", MATRIX_SEED);

  for (const cell of COLLIE_HTTP_CELLS) {
    if (isCollieCellSkipped(cell)) {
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
          const result = await runTsMatrixCell(cell, {
            binary: toolPath(testEnv.tools, "collie"),
            provingGround: await buildProvingGroundOptions(provingGround),
          });

          expect(result.negotiatedVersion).toBe(cell.revision);
          expect(result.toolCount).toBeGreaterThan(0);
          expect(result.cancelledCleanly).toBe(true);
          expect(result.docsPreview).toContain("Goodfetch Collie");
        },
      );
    }
  }
});

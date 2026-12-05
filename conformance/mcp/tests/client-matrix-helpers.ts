// Shared helpers for the split MCP TypeScript client matrix test files
// (ADR 0070, tickets #416 and #4382).
import fs from "node:fs";
import path from "node:path";
import { provingGroundObservations, taskStartUrl } from "@goodfetch/test-support";
import { type MatrixCell, REPO_ROOT, type runTsMatrixCell } from "../src/matrix-runner.ts";

export const MATRIX_SEED = 416;

export type MatrixTransport = MatrixCell["transport"];

export function readTsMatrixCells(transport?: MatrixTransport): readonly MatrixCell[] {
  const raw = fs.readFileSync(path.join(REPO_ROOT, "conformance/mcp/matrix.toml"), "utf8");
  const cells: MatrixCell[] = [];
  for (const block of raw.split("[[cell]]").slice(1)) {
    const rev = /revision\s*=\s*"([^"]+)"/.exec(block)?.[1];
    const client = /client\s*=\s*"([^"]+)"/.exec(block)?.[1];
    const cellTransport = /transport\s*=\s*"([^"]+)"/.exec(block)?.[1];
    if (
      (client === "typescript-v1" || client === "typescript-v2") &&
      (cellTransport === "stdio" || cellTransport === "http") &&
      (rev === "2025-03-26" || rev === "2025-06-18" || rev === "2025-11-25" || rev === "2026-07-28")
    ) {
      cells.push({ client, transport: cellTransport, revision: rev });
    }
  }
  if (cells.length === 0) {
    throw new Error("no TypeScript cells parsed from conformance/mcp/matrix.toml");
  }
  const filtered =
    transport === undefined ? cells : cells.filter((cell) => cell.transport === transport);
  if (filtered.length === 0) {
    throw new Error(
      `no TypeScript ${transport ?? "all"} cells parsed from conformance/mcp/matrix.toml`,
    );
  }
  return filtered;
}

/**
 * Returns true when the full MCP client matrix should run (Release suite or
 * T3 safety-net run with `GOODFETCH_MCP_MATRIX_FULL=1`).
 */
export function isFullMcpMatrix(): boolean {
  return (
    process.env["GOODFETCH_TEST_SUITE"] === "release" ||
    process.env["GOODFETCH_MCP_MATRIX_FULL"] === "1"
  );
}

/**
 * ADR 0070 (#1369): Pre-merge runs the newest revision with TypeScript v2
 * over both transports on Linux; Release and T3 (`GOODFETCH_MCP_MATRIX_FULL=1`)
 * run every cell on Linux and the stdio cells on every OS. Evaluate skip
 * conditions before fixture setup so skipped cells do not spawn TestEnv +
 * ProvingGround subprocesses.
 */
export function isCollieCellSkipped(cell: MatrixCell): boolean {
  const suite = process.env["GOODFETCH_TEST_SUITE"];
  const fullMatrix = isFullMcpMatrix();
  return (
    (!fullMatrix &&
      suite === "pre-merge" &&
      (process.platform !== "linux" ||
        cell.client !== "typescript-v2" ||
        cell.revision !== "2026-07-28")) ||
    (process.platform !== "linux" && cell.transport !== "stdio")
  );
}

// Covers: story:11-1134, mcp-profile:crawl
export const FOXHOUND_CELLS: readonly MatrixCell[] = [
  { client: "typescript-v1", transport: "stdio", revision: "2025-11-25" },
  { client: "typescript-v1", transport: "http", revision: "2025-11-25" },
  { client: "typescript-v2", transport: "stdio", revision: "2025-11-25" },
  { client: "typescript-v2", transport: "http", revision: "2025-11-25" },
  { client: "typescript-v2", transport: "stdio", revision: "2026-07-28" },
  { client: "typescript-v2", transport: "http", revision: "2026-07-28" },
];

export function foxhoundMatrixCells(transport: MatrixTransport): readonly MatrixCell[] {
  const filtered = FOXHOUND_CELLS.filter((cell) => cell.transport === transport);
  if (filtered.length === 0) {
    throw new Error(`no Foxhound ${transport} cells configured`);
  }
  return filtered;
}

export async function buildProvingGroundOptions(
  provingGround: Parameters<typeof taskStartUrl>[0],
): Promise<Parameters<typeof runTsMatrixCell>[1]["provingGround"]> {
  const url = await taskStartUrl(provingGround, "catalog/2");
  const resolve = Object.fromEntries(
    Object.entries(provingGround.resolve).map(([host, addr]) => [host, [addr]]),
  );
  return {
    url,
    resolve,
    privateRanges: Object.keys(provingGround.resolve),
    countObservations: async () => (await provingGroundObservations(provingGround)).requests.length,
  };
}

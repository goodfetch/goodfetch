// MCP conformance runner integration tests (ADR 0070, ticket #414):
// runs `conformance/mcp/run-conformance.mjs` (Pre-merge when MCP/catalog/conformance
// changes, and always in Release on Linux) and proves its StrictStdout and
// argument/failure guards catch bad servers.
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { test, toolPath } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import { REPO_ROOT } from "../src/matrix-runner.ts";
import { isFullMcpMatrix } from "./client-matrix-helpers.ts";

const RUN_CONFORMANCE = path.join(REPO_ROOT, "conformance/mcp/run-conformance.mjs");

function runNodeScript(
  args: readonly string[],
  env: Record<string, string | undefined> = process.env,
): Promise<{ readonly code: number; readonly stdout: string; readonly stderr: string }> {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, [RUN_CONFORMANCE, ...args], {
      cwd: REPO_ROOT,
      env,
      stdio: ["ignore", "pipe", "pipe"],
    });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (chunk: Buffer) => {
      stdout += chunk.toString("utf8");
    });
    child.stderr.on("data", (chunk: Buffer) => {
      stderr += chunk.toString("utf8");
    });
    child.on("error", reject);
    child.once("exit", (code) => {
      resolve({ code: code ?? 1, stdout, stderr });
    });
  });
}

function buildFixtureServerIfMissing(colliePath: string): string {
  const ext = process.platform === "win32" ? ".exe" : "";
  const sibling = path.join(path.dirname(colliePath), `goodfetch-mcp-fixture-server${ext}`);
  if (fs.existsSync(sibling)) {
    return sibling;
  }
  const targetDir = process.env["CARGO_TARGET_DIR"] ?? path.join(REPO_ROOT, "target");
  for (const profile of ["ci-test", "debug"]) {
    const candidate = path.join(targetDir, profile, `goodfetch-mcp-fixture-server${ext}`);
    if (fs.existsSync(candidate)) {
      return candidate;
    }
  }
  return sibling;
}

describe("MCP conformance runner (#414)", { tags: ["hermetic"] }, () => {
  test("rejects unknown MCP revision with exit code 2", async () => {
    const res = await runNodeScript(["1999-01-01"]);
    expect(res.code).toBe(2);
    expect(res.stderr).toContain("unknown MCP revision");
  });

  test("catches stray stdout written after tools/list during shutdown (StrictStdout)", async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "goodfetch-mcp-conf-bad-stdio-"));
    const scriptPath = path.join(dir, "leaking-stdio.mjs");
    fs.writeFileSync(
      scriptPath,
      `#!/usr/bin/env node
import readline from "node:readline";
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  if (!line.trim()) return;
  const req = JSON.parse(line);
  if (req.id === undefined) return;
  if (req.method === "initialize") {
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: req.id, result: { protocolVersion: "2025-11-25", capabilities: { tools: {} }, serverInfo: { name: "bad", version: "1.0.0" } } }) + "\\n");
  } else if (req.method === "tools/list") {
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: req.id, result: { tools: [] } }) + "\\n");
  }
});
rl.on("close", () => {
  process.stdout.write("leaked shutdown log line\\n");
});
`,
      { mode: 0o755 },
    );
    try {
      const res = await runNodeScript([
        "2026-07-28",
        "--target",
        "fixture",
        "--fixture-bin",
        scriptPath,
        "--skip-extensions",
      ]);
      expect(res.code).not.toBe(0);
      expect(res.stderr).toMatch(/StrictStdout|not JSON-RPC|Unexpected token|leaked shutdown/);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  test(
    "passes MCP conformance on Collie and the fixture server on Linux",
    { tags: ["story:11-233"] },
    async ({ testEnv, skip }) => {
      if (process.platform !== "linux") {
        skip("MCP conformance server tests run on Linux only");
      }
      const collieBin = toolPath(testEnv.tools, "collie");
      const fixtureBin = buildFixtureServerIfMissing(collieBin);
      const target = fs.existsSync(fixtureBin) ? "both" : "collie";
      // Pre-merge runs the newest revision (and its extensions at 2026-07-28);
      // Release, T3 (`GOODFETCH_MCP_MATRIX_FULL=1`), and direct runs run every
      // supported revision (ADR 0070, #1369).
      const fullMatrix = isFullMcpMatrix();
      const revisionArgs =
        !fullMatrix && process.env["GOODFETCH_TEST_SUITE"] === "pre-merge" ? ["2026-07-28"] : [];
      const res = await runNodeScript([
        ...revisionArgs,
        "--target",
        target,
        "--collie-bin",
        collieBin,
        ...(target === "both" ? ["--fixture-bin", fixtureBin] : []),
      ]);
      expect(res.code, `stdout:\n${res.stdout}\nstderr:\n${res.stderr}`).toBe(0);
    },
  );
});

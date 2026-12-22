// Unit tests for cross-platform `mcp-inspector` launcher resolution in `inspector-runner.ts`.
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { describe, expect, test } from "vitest";
import { inspectorBinPath, inspectorLaunch, MCP_CONFORMANCE_DIR } from "./inspector-runner.ts";

describe("inspectorLaunch", () => {
  test("resolves the pinned @modelcontextprotocol/inspector JS entrypoint and launches via node", () => {
    const entry = inspectorBinPath(MCP_CONFORMANCE_DIR);
    expect(entry).toMatch(/clients[\\/]launcher[\\/]build[\\/]index\.js$/);
    expect(fs.existsSync(entry)).toBe(true);

    const launch = inspectorLaunch(MCP_CONFORMANCE_DIR, "/custom/node");
    expect(launch).toEqual({
      command: "/custom/node",
      args: [entry],
    });
  });

  test("reads package.json bin entry so Windows never spawns a .cmd shim without a shell", () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "gf-insp-launch-"));
    try {
      const pkgDir = path.join(dir, "node_modules", "@modelcontextprotocol", "inspector");
      fs.mkdirSync(path.join(pkgDir, "dist"), { recursive: true });
      fs.writeFileSync(
        path.join(pkgDir, "package.json"),
        JSON.stringify({
          name: "@modelcontextprotocol/inspector",
          bin: { "mcp-inspector": "./dist/cli.mjs" },
        }),
      );

      const expectedEntry = path.join(pkgDir, "dist", "cli.mjs");
      expect(inspectorBinPath(dir)).toBe(expectedEntry);
      expect(inspectorLaunch(dir, "C:\\Program Files\\nodejs\\node.exe")).toEqual({
        command: "C:\\Program Files\\nodejs\\node.exe",
        args: [expectedEntry],
      });
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });
});

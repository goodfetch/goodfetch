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

    const launch = inspectorLaunch({
      conformanceDir: MCP_CONFORMANCE_DIR,
      execPath: "/custom/node",
    });
    expect(launch).toEqual({
      command: "/custom/node",
      args: [entry],
    });
  });

  test("reads package.json bin entries (JS and extensionless Node bins) for direct Node execution", () => {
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

      const expectedMjs = path.join(pkgDir, "dist", "cli.mjs");
      expect(inspectorBinPath(dir)).toBe(expectedMjs);
      expect(
        inspectorLaunch({ conformanceDir: dir, execPath: "C:\\Program Files\\nodejs\\node.exe" }),
      ).toEqual({
        command: "C:\\Program Files\\nodejs\\node.exe",
        args: [expectedMjs],
      });

      // Supports extensionless Node bins (e.g. `./bin/mcp-inspector`) as well as string `bin`.
      fs.writeFileSync(
        path.join(pkgDir, "package.json"),
        JSON.stringify({
          name: "@modelcontextprotocol/inspector",
          bin: { "mcp-inspector": "./bin/mcp-inspector" },
        }),
      );
      const expectedExtensionless = path.join(pkgDir, "bin", "mcp-inspector");
      expect(inspectorBinPath(dir)).toBe(expectedExtensionless);
      expect(
        inspectorLaunch({ conformanceDir: dir, execPath: "C:\\Program Files\\nodejs\\node.exe" }),
      ).toEqual({
        command: "C:\\Program Files\\nodejs\\node.exe",
        args: [expectedExtensionless],
      });

      fs.writeFileSync(
        path.join(pkgDir, "package.json"),
        JSON.stringify({
          name: "@modelcontextprotocol/inspector",
          bin: "./cli",
        }),
      );
      const expectedStringBin = path.join(pkgDir, "cli");
      expect(inspectorLaunch({ conformanceDir: dir, execPath: "/custom/node" })).toEqual({
        command: "/custom/node",
        args: [expectedStringBin],
      });
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  test("fails fast when package.json or its mcp-inspector bin entry is missing", () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "gf-insp-missing-"));
    try {
      expect(() => inspectorBinPath(dir)).toThrow(/Missing package manifest/);
      expect(() => inspectorLaunch({ conformanceDir: dir })).toThrow(/Missing package manifest/);

      const pkgDir = path.join(dir, "node_modules", "@modelcontextprotocol", "inspector");
      fs.mkdirSync(pkgDir, { recursive: true });
      fs.writeFileSync(
        path.join(pkgDir, "package.json"),
        JSON.stringify({
          name: "@modelcontextprotocol/inspector",
          bin: { other: "./bin/other.js" },
        }),
      );
      expect(() => inspectorBinPath(dir)).toThrow(/has no "mcp-inspector" bin entry/);
      expect(() => inspectorLaunch({ conformanceDir: dir })).toThrow(
        /has no "mcp-inspector" bin entry/,
      );
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });
});

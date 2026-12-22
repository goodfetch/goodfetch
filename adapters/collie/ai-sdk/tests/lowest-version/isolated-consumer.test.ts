// Negative and positive tests for the isolated lowest-peer declaration checker
// (ADR 0070; CH-21): verifies that broken `@goodfetch/*` `.d.ts` declarations
// referencing missing peer exports (`TS2305`) or invalid peer generic arity
// (`TS2707`) are rejected against the pinned lowest peer (`ai@7.0.0`), while
// valid `@goodfetch/*` declarations pass even when third-party peer `.d.ts`
// files produce diagnostics under `--skipLibCheck false`.
import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { describe, expect, test } from "vitest";
import { compileIsolatedConsumer, isOwnedDiagnosticFile } from "./isolated-consumer.ts";

const REPO_ROOT = resolve(import.meta.dirname, "../../../../..");
const DIR_SYMLINK_TYPE: "dir" | "junction" = process.platform === "win32" ? "junction" : "dir";

function expandWindowsRunnerShortPath(filePath: string): string {
  return filePath.replace(/RUNNER~1/i, "runneradmin");
}

const CONSUMER_USING_STAGED_ADAPTER = `
import { collieTools } from "@goodfetch/collie-ai-sdk";
import { generateText } from "ai";
import { MockLanguageModelV4 } from "ai/test";

export async function verify(): Promise<string> {
  const result = await generateText({
    model: new MockLanguageModelV4(),
    tools: collieTools(),
    prompt: "check types",
  });
  return result.text;
}
`;

function withIsolatedProject(adapterDts: string, run: (projectDir: string) => void): void {
  const projectDir = mkdtempSync(join(tmpdir(), "goodfetch-isolated-consumer-test-"));
  try {
    const nodeModulesDir = join(projectDir, "node_modules");
    const adapterDir = join(nodeModulesDir, "@goodfetch", "collie-ai-sdk");
    const distDir = join(adapterDir, "dist");
    mkdirSync(distDir, { recursive: true });

    writeFileSync(
      join(adapterDir, "package.json"),
      JSON.stringify(
        {
          name: "@goodfetch/collie-ai-sdk",
          version: "0.0.0",
          type: "module",
          exports: {
            ".": {
              types: "./dist/index.d.ts",
              default: "./dist/index.js",
            },
          },
        },
        null,
        2,
      ),
      "utf8",
    );
    writeFileSync(join(distDir, "index.d.ts"), adapterDts, "utf8");
    writeFileSync(
      join(distDir, "index.js"),
      "export function collieTools() { return {}; }\n",
      "utf8",
    );

    const link = (target: string, linkPath: string): void => {
      mkdirSync(dirname(linkPath), { recursive: true });
      symlinkSync(target, linkPath, DIR_SYMLINK_TYPE);
    };
    link(join(REPO_ROOT, "node_modules", "@types", "node"), join(nodeModulesDir, "@types", "node"));
    link(join(import.meta.dirname, "node_modules", "ai"), join(nodeModulesDir, "ai"));

    writeFileSync(
      join(projectDir, "package.json"),
      JSON.stringify(
        { name: "isolated-consumer-negative-test", private: true, type: "module" },
        null,
        2,
      ),
      "utf8",
    );
    writeFileSync(join(projectDir, "consumer.ts"), CONSUMER_USING_STAGED_ADAPTER, "utf8");

    run(projectDir);
  } finally {
    rmSync(projectDir, { recursive: true, force: true });
  }
}

describe("isolated lowest-peer declaration checker", { tags: ["hermetic"] }, () => {
  test("rejects @goodfetch .d.ts referencing a missing lowest-peer export (TS2305)", () => {
    const brokenMissingExportDts = `
import type { NonExistentPeerTypeFromFutureVersion } from "ai";
export declare function collieTools(): Record<string, NonExistentPeerTypeFromFutureVersion>;
`;
    withIsolatedProject(brokenMissingExportDts, (projectDir) => {
      expect(() => compileIsolatedConsumer(projectDir)).toThrow(/TS2305/);
    });
  });

  test("rejects @goodfetch .d.ts using invalid lowest-peer generic arity (TS2707)", () => {
    const brokenArityDts = `
import type { Tool } from "ai";
export declare function collieTools(): Record<string, Tool<unknown, unknown, unknown, unknown, unknown>>;
`;
    withIsolatedProject(brokenArityDts, (projectDir) => {
      expect(() => compileIsolatedConsumer(projectDir)).toThrow(/TS2707/);
    });
  });

  test("accepts valid @goodfetch .d.ts despite third-party lowest-peer .d.ts diagnostics", () => {
    const validDts = `
import type { Tool } from "ai";
export declare function collieTools(): Record<string, Tool<Record<string, unknown>, unknown>>;
`;
    withIsolatedProject(validDts, (projectDir) => {
      expect(() => compileIsolatedConsumer(projectDir)).not.toThrow();
    });
  });

  test("recognizes owned diagnostic paths across Windows 8.3 short paths, drive-letter casing, and slashes", () => {
    const shortProjectDir = "C:\\Users\\RUNNER~1\\AppData\\Local\\Temp\\gf-isolated-1";
    const realProjectDir = "C:\\Users\\runneradmin\\AppData\\Local\\Temp\\gf-isolated-1";
    const winOpts = { platform: "win32" as const, resolveRealPath: expandWindowsRunnerShortPath };

    expect(
      isOwnedDiagnosticFile({
        rawPath:
          "c:/Users/runneradmin/AppData/Local/Temp/gf-isolated-1/node_modules/@goodfetch/collie-ai-sdk/dist/index.d.ts",
        projectDir: shortProjectDir,
        realProjectDir,
        ...winOpts,
      }),
    ).toBe(true);
    expect(
      isOwnedDiagnosticFile({
        rawPath:
          "C:\\Users\\RUNNER~1\\AppData\\Local\\Temp\\gf-isolated-1\\node_modules\\@goodfetch\\collie-ai-sdk\\dist\\index.d.ts",
        projectDir: realProjectDir,
        realProjectDir,
        ...winOpts,
      }),
    ).toBe(true);
    expect(
      isOwnedDiagnosticFile({
        rawPath: "c:/Users/RUNNER~1/AppData/Local/Temp/gf-isolated-1/consumer.ts",
        projectDir: realProjectDir,
        realProjectDir,
        ...winOpts,
      }),
    ).toBe(true);
    expect(
      isOwnedDiagnosticFile({
        rawPath: "node_modules\\@GOODFETCH\\collie-ai-sdk\\dist\\index.d.ts",
        projectDir: shortProjectDir,
        realProjectDir,
        ...winOpts,
      }),
    ).toBe(true);

    // Third-party peer declarations and lookalike scopes must NOT be treated as owned.
    expect(
      isOwnedDiagnosticFile({
        rawPath:
          "c:/Users/runneradmin/AppData/Local/Temp/gf-isolated-1/node_modules/ai/dist/index.d.ts",
        projectDir: shortProjectDir,
        realProjectDir,
        ...winOpts,
      }),
    ).toBe(false);
    expect(
      isOwnedDiagnosticFile({
        rawPath:
          "C:\\Users\\runneradmin\\AppData\\Local\\Temp\\gf-isolated-1\\node_modules\\@goodfetch-other\\pkg\\index.d.ts",
        projectDir: shortProjectDir,
        realProjectDir,
        ...winOpts,
      }),
    ).toBe(false);
  });

  test("strips Windows verbatim prefixes (\\\\?\\ and \\\\?\\UNC\\) when matching owned diagnostic paths", () => {
    const projectDir = "C:\\Users\\runneradmin\\AppData\\Local\\Temp\\gf-isolated-1";
    const verbatimProjectDir = "\\\\?\\C:\\Users\\runneradmin\\AppData\\Local\\Temp\\gf-isolated-1";
    const winOpts = { platform: "win32" as const, resolveRealPath: expandWindowsRunnerShortPath };

    expect(
      isOwnedDiagnosticFile({
        rawPath:
          "\\\\?\\C:\\Users\\runneradmin\\AppData\\Local\\Temp\\gf-isolated-1\\node_modules\\@goodfetch\\collie-ai-sdk\\dist\\index.d.ts",
        projectDir,
        realProjectDir: projectDir,
        ...winOpts,
      }),
    ).toBe(true);
    expect(
      isOwnedDiagnosticFile({
        rawPath: "c:/Users/runneradmin/AppData/Local/Temp/gf-isolated-1/consumer.ts",
        projectDir,
        realProjectDir: verbatimProjectDir,
        ...winOpts,
      }),
    ).toBe(true);
    expect(
      isOwnedDiagnosticFile({
        rawPath:
          "\\\\?\\C:\\Users\\runneradmin\\AppData\\Local\\Temp\\gf-isolated-1\\node_modules\\ai\\dist\\index.d.ts",
        projectDir,
        realProjectDir: verbatimProjectDir,
        ...winOpts,
      }),
    ).toBe(false);

    const uncProjectDir = "\\\\buildhost\\Temp\\gf-isolated-1";
    const verbatimUncProjectDir = "\\\\?\\UNC\\buildhost\\Temp\\gf-isolated-1";
    expect(
      isOwnedDiagnosticFile({
        rawPath:
          "\\\\?\\UNC\\buildhost\\Temp\\gf-isolated-1\\node_modules\\@goodfetch\\collie-ai-sdk\\dist\\index.d.ts",
        projectDir: uncProjectDir,
        realProjectDir: verbatimUncProjectDir,
        ...winOpts,
      }),
    ).toBe(true);
    expect(
      isOwnedDiagnosticFile({
        rawPath: "//buildhost/Temp/gf-isolated-1/consumer.ts",
        projectDir: uncProjectDir,
        realProjectDir: verbatimUncProjectDir,
        ...winOpts,
      }),
    ).toBe(true);
    expect(
      isOwnedDiagnosticFile({
        rawPath: "\\\\?\\UNC\\buildhost\\Temp\\gf-isolated-1\\node_modules\\ai\\dist\\index.d.ts",
        projectDir: uncProjectDir,
        realProjectDir: verbatimUncProjectDir,
        ...winOpts,
      }),
    ).toBe(false);
  });

  test("matches owned diagnostic paths when projectDir or rawPath stays an unexpanded 8.3 short path", () => {
    const shortProjectDir = "C:\\Users\\RUNNER~1\\AppData\\Local\\Temp\\gf-isolated-1";
    const realProjectDir = "C:\\Users\\runneradmin\\AppData\\Local\\Temp\\gf-isolated-1";

    // Both projectDir and realProjectDir are unexpanded short paths while tsc emits the long path.
    expect(
      isOwnedDiagnosticFile({
        rawPath: "c:/Users/runneradmin/AppData/Local/Temp/gf-isolated-1/consumer.ts",
        projectDir: shortProjectDir,
        realProjectDir: shortProjectDir,
        platform: "win32",
        resolveRealPath: expandWindowsRunnerShortPath,
      }),
    ).toBe(true);

    // rawPath stays an unexpanded short path and realpath cannot expand it (identity or ENOENT).
    expect(
      isOwnedDiagnosticFile({
        rawPath:
          "C:\\Users\\RUNNER~1\\AppData\\Local\\Temp\\gf-isolated-1\\node_modules\\@goodfetch\\collie-ai-sdk\\dist\\index.d.ts",
        projectDir: shortProjectDir,
        realProjectDir,
        platform: "win32",
        resolveRealPath: (filePath) => filePath,
      }),
    ).toBe(true);
    expect(
      isOwnedDiagnosticFile({
        rawPath: "C:\\Users\\RUNNER~1\\AppData\\Local\\Temp\\gf-isolated-1\\consumer.ts",
        projectDir: shortProjectDir,
        realProjectDir,
        platform: "win32",
        resolveRealPath: () => {
          throw new Error("ENOENT");
        },
      }),
    ).toBe(true);
    expect(
      isOwnedDiagnosticFile({
        rawPath:
          "C:\\Users\\RUNNER~1\\AppData\\Local\\Temp\\gf-isolated-1\\node_modules\\ai\\dist\\index.d.ts",
        projectDir: shortProjectDir,
        realProjectDir,
        platform: "win32",
        resolveRealPath: (filePath) => filePath,
      }),
    ).toBe(false);
  });
});

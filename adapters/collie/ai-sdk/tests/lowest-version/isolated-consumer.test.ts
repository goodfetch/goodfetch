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
import { compileIsolatedConsumer } from "./isolated-consumer.ts";

const REPO_ROOT = resolve(import.meta.dirname, "../../../../..");
const DIR_SYMLINK_TYPE: "dir" | "junction" = process.platform === "win32" ? "junction" : "dir";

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
});

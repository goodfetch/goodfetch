// Deterministic fast T1 TypeScript packaging & compiler complexity budgets
// (Spec #4664 / #4711): enforces ESM module-count ceilings across the three TS
// SDKs and `tsc --extendedDiagnostics` structural bounds (Files, Types,
// Instantiations, Symbols) without wall-clock flakiness.
import { execFileSync } from "node:child_process";
import { existsSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { describe, expect, test } from "vitest";

const REPO_ROOT = resolve(fileURLToPath(new URL("../../../..", import.meta.url)));

interface ExtendedDiagnostics {
  readonly files: number;
  readonly identifiers: number;
  readonly symbols: number;
  readonly types: number;
  readonly instantiations: number;
}

function parseExtendedDiagnostics(output: string): ExtendedDiagnostics {
  const metric = (label: string): number => {
    const match = new RegExp(`^${label}:\\s+(\\d+)\\s*$`, "m").exec(output);
    if (match === null || match[1] === undefined) {
      throw new Error(`missing "${label}" in tsc --extendedDiagnostics output:\n${output}`);
    }
    return Number.parseInt(match[1], 10);
  };
  return {
    files: metric("Files"),
    identifiers: metric("Identifiers"),
    symbols: metric("Symbols"),
    types: metric("Types"),
    instantiations: metric("Instantiations"),
  };
}

function countLoadedEsmModules(entryPath: string): number {
  const script = `
    import { registerHooks } from "node:module";
    const loaded = new Set();
    registerHooks({
      resolve(specifier, context, nextResolve) {
        const res = nextResolve(specifier, context);
        if (res.url.startsWith("file://")) loaded.add(res.url);
        return res;
      },
    });
    await import(${JSON.stringify(pathToFileURL(entryPath).href)});
    process.stdout.write(String(loaded.size));
  `;
  const stdout = execFileSync(process.execPath, ["--input-type=module", "-e", script], {
    cwd: REPO_ROOT,
    encoding: "utf8",
  });
  const count = Number.parseInt(stdout.trim(), 10);
  if (!Number.isInteger(count) || count <= 0) {
    throw new Error(`invalid ESM module count for ${entryPath}: ${stdout}`);
  }
  return count;
}

describe("TypeScript T1 ESM module-count and tsc --extendedDiagnostics budgets", () => {
  test("enforces ESM module-count ceilings across Collie client, Collie, and Foxhound SDKs", () => {
    const budgets: readonly { readonly pkg: string; readonly maxModules: number }[] = [
      { pkg: "collie-client", maxModules: 55 },
      { pkg: "collie", maxModules: 95 },
      { pkg: "foxhound", maxModules: 115 },
    ];

    for (const { pkg, maxModules } of budgets) {
      const distEntry = join(REPO_ROOT, "sdks", "typescript", pkg, "dist", "index.js");
      const srcEntry = join(REPO_ROOT, "sdks", "typescript", pkg, "src", "index.ts");
      const entry = existsSync(distEntry) ? distEntry : srcEntry;
      const count = countLoadedEsmModules(entry);
      expect(count, `${pkg} loaded ESM modules (${entry})`).toBeLessThanOrEqual(maxModules);
    }
  });

  test("enforces tsc --extendedDiagnostics structural bounds on @goodfetch/collie-client", () => {
    const tscScript = join(REPO_ROOT, "node_modules", "typescript", "bin", "tsc");
    const tsconfig = join(REPO_ROOT, "sdks", "typescript", "collie-client", "tsconfig.json");
    const output = execFileSync(
      process.execPath,
      [tscScript, "-p", tsconfig, "--noEmit", "--extendedDiagnostics"],
      {
        cwd: REPO_ROOT,
        encoding: "utf8",
      },
    );
    const diagnostics = parseExtendedDiagnostics(output);

    expect(diagnostics.files, "tsc Files ceiling").toBeLessThanOrEqual(400);
    expect(diagnostics.symbols, "tsc Symbols ceiling").toBeLessThanOrEqual(270_000);
    expect(diagnostics.types, "tsc Types ceiling").toBeLessThanOrEqual(145_000);
    expect(diagnostics.instantiations, "tsc Instantiations ceiling").toBeLessThanOrEqual(180_000);
  });
});

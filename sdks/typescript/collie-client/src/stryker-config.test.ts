// Verifies StrykerJS's configuration for the TypeScript SDK (ADR 0072,
// ADR 0099): mutates the hand-written runtime of every SDK package, skips
// every `generated/` file and every test file, and gates on no score.
import { existsSync, readdirSync } from "node:fs";
import { dirname, join, posix, relative } from "node:path";
import { pathToFileURL } from "node:url";
import { describe, expect, it } from "vitest";

interface StrykerMutationConfig {
  readonly mutate: readonly string[];
  readonly thresholds: {
    readonly break: number | null;
  };
}

function findRepoRoot(start: string): string {
  let current = start;
  for (;;) {
    if (existsSync(join(current, "justfile")) && existsSync(join(current, "sdks", "typescript"))) {
      return current;
    }
    const parent = dirname(current);
    if (parent === current) {
      throw new Error("could not locate repository root containing sdks/typescript/");
    }
    current = parent;
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function parseStrykerConfig(value: unknown): StrykerMutationConfig {
  if (!isRecord(value)) {
    throw new TypeError("stryker.config.mjs default export must be an object");
  }
  const { mutate, thresholds } = value;
  if (!Array.isArray(mutate) || !mutate.every((item): item is string => typeof item === "string")) {
    throw new TypeError("stryker.config.mjs mutate must be a string array");
  }
  if (!isRecord(thresholds)) {
    throw new TypeError("stryker.config.mjs thresholds must be an object");
  }
  const breakThreshold = thresholds["break"];
  if (breakThreshold !== null && typeof breakThreshold !== "number") {
    throw new TypeError("stryker.config.mjs thresholds.break must be null or a number");
  }
  return {
    mutate,
    thresholds: { break: breakThreshold },
  };
}

function collectFiles(root: string, dir: string): string[] {
  const results: string[] = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === "node_modules" || entry.name.startsWith(".")) {
      continue;
    }
    const full = join(dir, entry.name);
    if (entry.isDirectory()) {
      results.push(...collectFiles(root, full));
    } else if (entry.isFile()) {
      results.push(relative(root, full).split("\\").join("/"));
    }
  }
  return results;
}

function selectMutatedFiles(files: readonly string[], patterns: readonly string[]): string[] {
  const includes = patterns.filter((pattern) => !pattern.startsWith("!"));
  const excludes = patterns
    .filter((pattern) => pattern.startsWith("!"))
    .map((pattern) => pattern.slice(1));

  return files
    .filter((file) => includes.some((pattern) => posix.matchesGlob(file, pattern)))
    .filter((file) => !excludes.some((pattern) => posix.matchesGlob(file, pattern)))
    .toSorted();
}

describe("stryker.config.mjs", () => {
  it("mutates hand-written TypeScript SDK runtimes and skips every generated/ and test file", async () => {
    const repoRoot = findRepoRoot(import.meta.dirname);
    const configUrl = pathToFileURL(
      join(repoRoot, "sdks", "typescript", "stryker.config.mjs"),
    ).href;
    const loaded: unknown = await import(configUrl);
    if (!isRecord(loaded)) {
      throw new TypeError("stryker.config.mjs did not export a module object");
    }
    const config = parseStrykerConfig(loaded["default"]);

    expect(config.thresholds.break).toBeNull();

    const allTsSdkFiles = collectFiles(repoRoot, join(repoRoot, "sdks", "typescript"));
    const selected = selectMutatedFiles(allTsSdkFiles, config.mutate);

    expect(selected.length).toBeGreaterThan(0);

    // Every hand-written SDK package must have runtime files included.
    for (const pkg of ["collie-client", "collie", "foxhound"]) {
      const prefix = `sdks/typescript/${pkg}/src/`;
      const packageFiles = selected.filter((file) => file.startsWith(prefix));
      expect(packageFiles.length, `expected hand-written runtime files in ${pkg}`).toBeGreaterThan(
        0,
      );
    }

    // No generated/ file or test file may ever be selected.
    const generatedSelected = selected.filter((file) => file.includes("/generated/"));
    expect(generatedSelected).toEqual([]);

    const testSelected = selected.filter(
      (file) => file.endsWith(".test.ts") || file.endsWith(".test-d.ts"),
    );
    expect(testSelected).toEqual([]);

    // Confirm generated/ files actually exist in the tree so the exclusion is non-vacuous.
    const generatedPresent = allTsSdkFiles.filter(
      (file) => file.includes("/generated/") && file.endsWith(".ts"),
    );
    expect(generatedPresent.length).toBeGreaterThan(0);
  });
});

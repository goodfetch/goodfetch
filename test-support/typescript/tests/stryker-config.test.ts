// Verifies StrykerJS's configuration for the TypeScript SDK (ADR 0072,
// ADR 0099): mutates the hand-written runtime of every SDK package, skips
// every `generated/` file and every test file, and gates on no score.
import { execFileSync } from "node:child_process";
import { existsSync, mkdtempSync, readdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, relative } from "node:path";
import { pathToFileURL } from "node:url";
import { beforeAll, describe, expect, test } from "vitest";

const STRYKER_CONFIG_REL = "sdks/typescript/stryker.config.mjs";

const INSPECT_STRYKER_SCRIPT = `
import { Stryker } from "@stryker-mutator/core";

const [configFile, tempDirName, nodePath] = process.argv.slice(1);
const stryker = new Stryker({
  configFile,
  inPlace: false,
  dryRunOnly: true,
  concurrency: 1,
  symlinkNodeModules: false,
  testRunner: "command",
  commandRunner: { command: \`"\${nodePath}" -e ""\` },
  plugins: [],
  reporters: [],
  tempDirName,
  cleanTempDir: "always",
  logLevel: "debug",
  fileLogLevel: "off",
  allowConsoleColors: false,
});
await stryker.runMutationTest();
`;

interface StrykerThresholds {
  readonly break: number | null;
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

function parseStrykerThresholds(value: unknown): StrykerThresholds {
  if (!isRecord(value)) {
    throw new TypeError("stryker.config.mjs default export must be an object");
  }
  const { thresholds } = value;
  if (!isRecord(thresholds)) {
    throw new TypeError("stryker.config.mjs thresholds must be an object");
  }
  const breakThreshold = thresholds["break"];
  if (breakThreshold !== null && typeof breakThreshold !== "number") {
    throw new TypeError("stryker.config.mjs thresholds.break must be null or a number");
  }
  return { break: breakThreshold };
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

function parseFilesToMutate(output: string, repoRoot: string): string[] {
  const match = /DEBUG ProjectReader Files to mutate:\s*(\[[\s\S]*?\n\]|\[\])/.exec(output);
  if (match?.[1] === undefined) {
    throw new Error("Stryker debug output did not report ProjectReader Files to mutate");
  }
  const parsed: unknown = JSON.parse(match[1]);
  if (!Array.isArray(parsed) || !parsed.every((item): item is string => typeof item === "string")) {
    throw new TypeError("ProjectReader Files to mutate must be a JSON string array");
  }
  return parsed.map((file) => relative(repoRoot, file).split("\\").join("/")).toSorted();
}

describe("sdks/typescript/stryker.config.mjs", { tags: ["hermetic"] }, () => {
  const repoRoot = findRepoRoot(import.meta.dirname);
  let thresholds: StrykerThresholds;
  let selected: string[] = [];

  beforeAll(async () => {
    const configUrl = pathToFileURL(join(repoRoot, STRYKER_CONFIG_REL)).href;
    const loaded: unknown = await import(configUrl);
    if (!isRecord(loaded)) {
      throw new TypeError("stryker.config.mjs did not export a module object");
    }
    thresholds = parseStrykerThresholds(loaded["default"]);

    const tempDirName = mkdtempSync(join(tmpdir(), "goodfetch-stryker-config-"));
    try {
      const output = execFileSync(
        process.execPath,
        [
          "--input-type=module",
          "-e",
          INSPECT_STRYKER_SCRIPT,
          STRYKER_CONFIG_REL,
          tempDirName,
          process.execPath,
        ],
        { cwd: repoRoot, encoding: "utf8" },
      );
      selected = parseFilesToMutate(output, repoRoot);
    } finally {
      rmSync(tempDirName, { recursive: true, force: true });
    }
  }, 60_000);

  test("disables breaking on mutation score", () => {
    expect(thresholds.break).toBeNull();
  });

  test.for(["collie-client", "collie", "foxhound"])(
    "mutates hand-written runtime files in %s",
    (pkg) => {
      const prefix = `sdks/typescript/${pkg}/src/`;
      const packageFiles = selected.filter((file) => file.startsWith(prefix));
      expect(packageFiles.length, `expected hand-written runtime files in ${pkg}`).toBeGreaterThan(
        0,
      );
    },
  );

  test("skips every generated/ and test file non-vacuously", () => {
    expect(selected.length).toBeGreaterThan(0);

    const generatedSelected = selected.filter((file) => file.includes("/generated/"));
    expect(generatedSelected).toEqual([]);

    const testSelected = selected.filter(
      (file) => file.endsWith(".test.ts") || file.endsWith(".test-d.ts"),
    );
    expect(testSelected).toEqual([]);

    const allTsSdkFiles = collectFiles(repoRoot, join(repoRoot, "sdks", "typescript"));
    const generatedPresent = allTsSdkFiles.filter(
      (file) => file.includes("/generated/") && file.endsWith(".ts"),
    );
    expect(generatedPresent.length).toBeGreaterThan(0);
  });
});

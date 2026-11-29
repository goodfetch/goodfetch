// Mutation testing of the TypeScript SDK's hand-written runtime only (ADR 0072,
// ADR 0099; issue 3097): StrykerJS mutates `sdks/typescript/*/src/**/*.ts`,
// skips every `generated/` file and every test file, gates no score, and runs
// only in the weekly tier (never in an active CI workflow).
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { describe, expect, test } from "vitest";

const REPO_ROOT = fileURLToPath(new URL("../../../..", import.meta.url));

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

describe("TypeScript SDK mutation configuration (StrykerJS)", () => {
  test("mutates only hand-written runtime files and skips generated/ and tests", async () => {
    const mod: unknown = await import(
      pathToFileURL(join(REPO_ROOT, "sdks", "typescript", "stryker.config.mjs")).href
    );
    const config = isRecord(mod) ? mod["default"] : undefined;
    expect(isRecord(config)).toBe(true);
    if (!isRecord(config)) {
      throw new Error("stryker.config.mjs must default-export a config object");
    }
    expect(config["mutate"]).toEqual([
      "sdks/typescript/*/src/**/*.ts",
      "!**/generated/**",
      "!**/*.test.ts",
      "!**/*.test-d.ts",
    ]);
    expect(config["testRunner"]).toBe("vitest");
    const thresholds = config["thresholds"];
    expect(isRecord(thresholds) ? thresholds["break"] : undefined).toBeNull();
  });

  test("runs only in the weekly tier, not in pull-request or release workflows", () => {
    const workflowsDir = join(REPO_ROOT, ".github", "workflows");
    const nonWeekly = readdirSync(workflowsDir).filter(
      (name) =>
        (name.endsWith(".yml") || name.endsWith(".yaml")) &&
        (name.includes("release") || name.includes("pr") || name.includes("ci")),
    );
    for (const file of nonWeekly) {
      const text = readFileSync(join(workflowsDir, file), "utf8");
      expect(text, `${file} does not run StrykerJS`).not.toContain("mutants-sdks");
    }
  });
});

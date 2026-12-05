// Plain-script execution of a Foxhound crawl with no web framework
// (spec #611, issue #1506; ADRs 0078, 0081).
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { judgeTask, taskStartUrl, test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import type { Product } from "./programs/catalog.ts";

function isProduct(value: unknown): value is Product {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    return false;
  }
  const obj: Record<string, unknown> = Object.fromEntries(Object.entries(value));
  return (
    typeof obj["id"] === "string" &&
    typeof obj["name"] === "string" &&
    typeof obj["price"] === "string"
  );
}

function parseScriptOutput(raw: unknown): {
  readonly lifecycle: string;
  readonly records: readonly Product[];
} {
  if (typeof raw !== "object" || raw === null || Array.isArray(raw)) {
    throw new Error("expected JSON object from plain script");
  }
  const obj: Record<string, unknown> = Object.fromEntries(Object.entries(raw));
  const lifecycle = obj["lifecycle"];
  const records = obj["records"];
  if (typeof lifecycle !== "string" || !Array.isArray(records) || !records.every(isProduct)) {
    throw new Error(`unexpected plain script output: ${JSON.stringify(raw)}`);
  }
  return { lifecycle, records };
}

describe("Foxhound plain TypeScript script without a framework", { tags: ["hermetic"] }, () => {
  test.override("product", "foxhound");
  test.override("provingGroundSeed", 1506);
  test.override("withBrowser", false);

  test(
    "runs the catalog crawl from a standalone TypeScript script with no framework",
    { tags: ["story:11-1124"] },
    async ({ env, testEnv, provingGround, processes }) => {
      const startUrl = await taskStartUrl(provingGround, "catalog/1");
      const outputPath = join(testEnv.folder, "ts-plain-script.json");

      const childEnv: Record<string, string> = {
        ...env,
        GF_TEST_1506_RESOLVE: JSON.stringify(provingGround.resolve),
        GF_TEST_1506_URL: startUrl,
        GF_TEST_1506_OUT: outputPath,
      };
      const program = processes.spawn(
        process.execPath,
        [
          "--no-warnings=ExperimentalWarning",
          join(import.meta.dirname, "fixtures", "plain-script-crawl.ts"),
        ],
        { env: childEnv },
      );
      const stdout: Buffer[] = [];
      const stderr: Buffer[] = [];
      program.child.stdout.on("data", (bytes: Buffer) => stdout.push(bytes));
      program.child.stderr.on("data", (bytes: Buffer) => stderr.push(bytes));
      program.child.stdin.end();

      const exit = await program.exit;
      expect({
        exit,
        stdout: Buffer.concat(stdout).toString(),
        stderr: Buffer.concat(stderr).toString(),
      }).toEqual({ exit: { code: 0, signal: null }, stdout: "", stderr: "" });

      const parsed = parseScriptOutput(JSON.parse(await readFile(outputPath, "utf8")));
      expect(parsed.lifecycle).toBe("finished");
      expect(parsed.records).toHaveLength(100);
      const answer = await judgeTask(provingGround, {
        task: "catalog/1",
        records: parsed.records,
      });
      expect(answer.outcome).toBe("verified");
    },
  );
});

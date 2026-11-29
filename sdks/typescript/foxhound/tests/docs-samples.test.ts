// Runs every extracted TypeScript docs sample for Foxhound against a local
// Proving ground and records the executed case count for `xtask docs-samples
// check` (ADR 0068, ADR 0097).
import { existsSync } from "node:fs";
import { join, resolve } from "node:path";
import { productEnv, test } from "@goodfetch/test-support";
import {
  readDocsManifest,
  runTypeScriptSample,
  selectDocsSamples,
  writeRunnerCount,
} from "@goodfetch/test-support/docs-samples";
import { afterAll, describe, expect } from "vitest";

const repoRoot = resolve(import.meta.dirname, "../../../..");
const manifestDir = join(repoRoot, "target/docs-samples");
const manifestPath = join(manifestDir, "manifest.json");
const samples = existsSync(manifestPath)
  ? selectDocsSamples(readDocsManifest(manifestPath), {
      runner: "vitest",
      product: "foxhound",
      check: "run",
    })
  : [];

describe("Foxhound TypeScript docs samples", () => {
  test.override("provingGroundSeed", 1);
  test.override("withBrowser", true);

  let executed = 0;

  afterAll(() => {
    if (existsSync(manifestPath)) {
      writeRunnerCount(join(manifestDir, "counts/vitest-foxhound.json"), {
        runner: "vitest",
        product: "foxhound",
        count: executed,
      });
    }
  });

  for (const sample of samples) {
    test(`${sample.page}:${sample.line}`, async ({ testEnv, provingGround }) => {
      expect(sample.file).not.toBeNull();
      const sourcePath = join(manifestDir, sample.file ?? "");
      const origin = `http://${provingGround.address}`;
      const env = productEnv(testEnv, "foxhound");
      await runTypeScriptSample(sourcePath, {
        origin,
        workDir: join(testEnv.folder, `sample-${sample.line}`),
        repoRoot,
        env,
      });
      executed += 1;
    });
  }
});

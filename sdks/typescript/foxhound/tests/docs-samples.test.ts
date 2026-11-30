// Runs every extracted TypeScript docs sample for Foxhound against a local
// Proving ground and records the executed case count for `xtask docs-samples
// check` (ADR 0068, ADR 0097).
import { resolve } from "node:path";
import { defineDocsSamplesSuite } from "@goodfetch/test-support/docs-samples";
import { describe } from "vitest";

describe("Foxhound docs samples", () => {
  defineDocsSamplesSuite({
    product: "foxhound",
    repoRoot: resolve(import.meta.dirname, "../../../.."),
  });
});

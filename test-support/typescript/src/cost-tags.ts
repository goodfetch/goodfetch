// Runtime cost-tag guards for Vitest test-support helpers (spec #4339 / N6).
// Every non-unit Vitest test carries exactly one cost tag (`hermetic`,
// `browser`, `container`, or `registry`). Heavy helpers verify the active
// Vitest test's tags before starting a browser, container, or local registry
// so a misclassified test fails immediately instead of running silently under
// `hermetic`.
import { TestRunner } from "vitest";
import { TestSupportError } from "./errors.ts";

/** Canonical Vitest cost tags declared in the root `vitest.config.ts`. */
export const VITEST_COST_TAGS: readonly ["hermetic", "browser", "container", "registry"] = [
  "hermetic",
  "browser",
  "container",
  "registry",
] as const;

/** A canonical Vitest cost tag. */
export type VitestCostTag = (typeof VITEST_COST_TAGS)[number];

/** Heavy Vitest cost tags enforced by runtime test-support guards. */
export type RequiredHeavyCostTag = Exclude<VitestCostTag, "hermetic">;

/** Minimal subset of a Vitest task inspected for cost tags. */
export interface TaggedTestTask {
  readonly name?: string | undefined;
  readonly fullName?: string | undefined;
  readonly tags?: readonly string[] | undefined;
}

/**
 * Verifies that the active Vitest test declares `required` among its tags,
 * throwing `TestSupportError("cost_tag_missing")` immediately otherwise.
 *
 * When `task` is omitted, reads the active test from `TestRunner.getCurrentTest()`.
 */
export function requireCostTag(
  required: RequiredHeavyCostTag,
  helperName: string,
  task?: TaggedTestTask,
): void {
  const activeTask: TaggedTestTask | undefined = task ?? TestRunner.getCurrentTest();
  if (activeTask === undefined) {
    return;
  }
  const tags = activeTask.tags ?? [];
  if (tags.includes(required)) {
    return;
  }
  const testLabel = activeTask.fullName ?? activeTask.name ?? "<unknown test>";
  const declared = tags.length === 0 ? "none" : tags.join(", ");
  throw new TestSupportError(
    "cost_tag_missing",
    `${helperName} requires the \`${required}\` Vitest cost tag, but \`${testLabel}\` declared [${declared}]; add \`{ tags: ["${required}"] }\` to the test or enclosing \`describe\``,
  );
}

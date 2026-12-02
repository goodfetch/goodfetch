import { describe, expect, it } from "vitest";
import {
  DOCS_AXE_CONCURRENCY_ENV,
  DOCS_PAGE_CONCURRENCY_ENV,
  PLAYWRIGHT_WORKERS_ENV,
  resolveDocsAxeConcurrency,
  resolveDocsPageConcurrency,
  resolvePlaywrightWorkers,
  resolveVitestWorkers,
  VITEST_WORKERS_ENV,
} from "./runner-grants.ts";

describe("runner-grants", () => {
  it("honors reserved-prefix grants across gate budgets", () => {
    const env = {
      [PLAYWRIGHT_WORKERS_ENV]: "14",
      [DOCS_PAGE_CONCURRENCY_ENV]: "6",
      [DOCS_AXE_CONCURRENCY_ENV]: "3",
      [VITEST_WORKERS_ENV]: "12",
    };
    expect(resolvePlaywrightWorkers(env)).toBe(14);
    expect(resolveDocsPageConcurrency(env)).toBe(6);
    expect(resolveDocsAxeConcurrency(env)).toBe(3);
    expect(resolveVitestWorkers(env)).toBe(12);
  });

  it("preserves bounded local and CI defaults when no grant is set", () => {
    expect(resolvePlaywrightWorkers({})).toBe(4);
    expect(resolveVitestWorkers({})).toBe(4);
    expect(resolveDocsPageConcurrency({})).toBe(4);
    expect(resolveDocsAxeConcurrency({})).toBe(2);

    expect(resolvePlaywrightWorkers({ CI: "true" })).toBe(8);
    expect(resolveVitestWorkers({ CI: "true" })).toBe(8);
  });

  it("ignores malformed or non-positive grant values safely", () => {
    const malformed = {
      [PLAYWRIGHT_WORKERS_ENV]: "0",
      [DOCS_PAGE_CONCURRENCY_ENV]: "-2",
      [DOCS_AXE_CONCURRENCY_ENV]: "abc",
      [VITEST_WORKERS_ENV]: "",
    };
    expect(resolvePlaywrightWorkers(malformed)).toBe(4);
    expect(resolveDocsPageConcurrency(malformed)).toBe(4);
    expect(resolveDocsAxeConcurrency(malformed)).toBe(2);
    expect(resolveVitestWorkers(malformed)).toBe(4);
  });
});

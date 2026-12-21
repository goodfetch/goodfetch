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
    expect(resolvePlaywrightWorkers(env, 4)).toBe(14);
    expect(resolveDocsPageConcurrency(env, 4)).toBe(6);
    expect(resolveDocsAxeConcurrency(env, 4)).toBe(3);
    expect(resolveVitestWorkers(env, 4)).toBe(12);
  });

  it("preserves bounded local and CI defaults when no grant is set", () => {
    expect(resolvePlaywrightWorkers({}, 16)).toBe(4);
    expect(resolveVitestWorkers({}, 16)).toBe(4);
    expect(resolveDocsPageConcurrency({}, 16)).toBe(4);
    expect(resolveDocsAxeConcurrency({}, 16)).toBe(2);

    expect(resolvePlaywrightWorkers({ CI: "true" }, 32)).toBe(8);
    expect(resolveVitestWorkers({ CI: "true" }, 32)).toBe(8);
    expect(resolveDocsPageConcurrency({ CI: "true" }, 32)).toBe(4);
    expect(resolveDocsAxeConcurrency({ CI: "true" }, 32)).toBe(2);
  });

  it("caps default workers and per-worker docs tab concurrency on smaller hosts", () => {
    expect(resolvePlaywrightWorkers({ CI: "true" }, 4)).toBe(4);
    expect(resolveVitestWorkers({ CI: "true" }, 4)).toBe(4);
    expect(resolveDocsPageConcurrency({ CI: "true" }, 4)).toBe(1);
    expect(resolveDocsAxeConcurrency({ CI: "true" }, 4)).toBe(1);

    expect(resolvePlaywrightWorkers({}, 2)).toBe(2);
    expect(resolveVitestWorkers({}, 2)).toBe(2);
    expect(resolveDocsPageConcurrency({}, 2)).toBe(1);
    expect(resolveDocsAxeConcurrency({}, 2)).toBe(1);

    expect(resolveDocsPageConcurrency({ [PLAYWRIGHT_WORKERS_ENV]: "2" }, 4)).toBe(2);
    expect(resolveDocsAxeConcurrency({ [PLAYWRIGHT_WORKERS_ENV]: "2" }, 4)).toBe(2);
  });

  it("ignores malformed or non-positive grant values safely", () => {
    const malformed = {
      [PLAYWRIGHT_WORKERS_ENV]: "0",
      [DOCS_PAGE_CONCURRENCY_ENV]: "-2",
      [DOCS_AXE_CONCURRENCY_ENV]: "abc",
      [VITEST_WORKERS_ENV]: "",
    };
    expect(resolvePlaywrightWorkers(malformed, 16)).toBe(4);
    expect(resolveDocsPageConcurrency(malformed, 16)).toBe(4);
    expect(resolveDocsAxeConcurrency(malformed, 16)).toBe(2);
    expect(resolveVitestWorkers(malformed, 16)).toBe(4);
  });
});

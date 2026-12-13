import { describe, expect, test } from "vitest";
import {
  DEFAULT_LEAK_SOAK_BUDGETS,
  evaluateLeakSoak,
  selectSoakRoutes,
  type HeapMetricsSnapshot,
} from "./spa-leak-soak.ts";

describe("spa-leak-soak", () => {
  test("selects 100 deterministic routes evenly distributed across a large sitemap", () => {
    const sitemap = Array.from(
      { length: 250 },
      (_, i) => `collie/page-${String(i).padStart(3, "0")}`,
    );
    const selected = selectSoakRoutes(sitemap, 100);
    expect(selected).toHaveLength(100);
    expect(new Set(selected).size).toBe(100);
    expect(selectSoakRoutes(sitemap, 100)).toEqual(selected);
  });

  test("cycles deterministically to reach 100 navigations when sitemap has fewer than 100 routes", () => {
    const sitemap = ["collie", "collie/install", "foxhound"];
    const selected = selectSoakRoutes(sitemap, 100);
    expect(selected).toHaveLength(100);
    expect(selected[0]).toBe("collie");
    expect(selected[3]).toBe("collie");
  });

  test("passes when retained DOM nodes, listeners, detached nodes, and heap stay bounded", () => {
    const baseline: HeapMetricsSnapshot = {
      domNodes: 420,
      jsEventListeners: 95,
      detachedDomNodes: 2,
      jsHeapUsedBytes: 12 * 1024 * 1024,
    };
    const final: HeapMetricsSnapshot = {
      domNodes: 432,
      jsEventListeners: 98,
      detachedDomNodes: 3,
      jsHeapUsedBytes: 14 * 1024 * 1024,
    };

    const result = evaluateLeakSoak(baseline, final, 100, DEFAULT_LEAK_SOAK_BUDGETS);
    expect(result.passed).toBe(true);
    expect(result.deltas.domNodes).toBe(12);
    expect(result.deltas.jsEventListeners).toBe(3);
    expect(result.deltas.detachedDomNodes).toBe(1);
    expect(result.failures).toEqual([]);
  });

  test("fails when DOM nodes, event listeners, detached nodes, or heap leak across 100 routes", () => {
    const baseline: HeapMetricsSnapshot = {
      domNodes: 400,
      jsEventListeners: 90,
      detachedDomNodes: 0,
      jsHeapUsedBytes: 10 * 1024 * 1024,
    };
    const leaking: HeapMetricsSnapshot = {
      domNodes: 1900,
      jsEventListeners: 450,
      detachedDomNodes: 180,
      jsHeapUsedBytes: 96 * 1024 * 1024,
    };

    const result = evaluateLeakSoak(baseline, leaking, 100, DEFAULT_LEAK_SOAK_BUDGETS);
    expect(result.passed).toBe(false);
    expect(result.failures.map((f) => f.metric)).toEqual([
      "domNodes",
      "jsEventListeners",
      "detachedDomNodes",
      "jsHeapUsedBytes",
    ]);
  });
});

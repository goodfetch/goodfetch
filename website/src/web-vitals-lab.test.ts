import { describe, expect, test } from "vitest";
import {
  comparePairedCwvRuns,
  computeInpMs,
  computeSessionWindowCls,
  DEFAULT_CWV_BUDGETS,
  evaluateCwvBudgets,
  filterLongAnimationFrames,
  summarizeRouteSamples,
  type CwvRouteSample,
} from "./web-vitals-lab.ts";

describe("web-vitals-lab", () => {
  test("computes W3C session-window CLS ignoring recent input shifts", () => {
    const cls = computeSessionWindowCls([
      { startTime: 100, value: 0.03, hadRecentInput: false },
      { startTime: 400, value: 0.04, hadRecentInput: false },
      { startTime: 700, value: 0.5, hadRecentInput: true },
      // Gap > 1000 ms starts a new session window:
      { startTime: 2200, value: 0.02, hadRecentInput: false },
      { startTime: 2500, value: 0.02, hadRecentInput: false },
    ]);
    expect(cls).toBeCloseTo(0.07, 6);
  });

  test("caps a single CLS session window at 5 seconds", () => {
    const cls = computeSessionWindowCls([
      { startTime: 0, value: 0.05, hadRecentInput: false },
      { startTime: 900, value: 0.05, hadRecentInput: false },
      { startTime: 1800, value: 0.05, hadRecentInput: false },
      { startTime: 2700, value: 0.05, hadRecentInput: false },
      { startTime: 3600, value: 0.05, hadRecentInput: false },
      { startTime: 4500, value: 0.05, hadRecentInput: false },
      // 5400 - 0 > 5000 ms -> starts a fresh window of 0.12
      { startTime: 5400, value: 0.12, hadRecentInput: false },
    ]);
    expect(cls).toBeCloseTo(0.3, 6);
  });

  test("computes INP by grouping on interactionId and taking worst interaction latency", () => {
    expect(computeInpMs([])).toBeNull();
    expect(computeInpMs([{ interactionId: 0, duration: 200, name: "pointermove" }])).toBeNull();

    const inp = computeInpMs([
      { interactionId: 1, duration: 24, name: "pointerdown" },
      { interactionId: 1, duration: 48, name: "click" },
      { interactionId: 2, duration: 16, name: "keydown" },
      { interactionId: 3, duration: 96, name: "click" },
    ]);
    expect(inp).toBe(96);
  });

  test("filters Long Animation Frames at or above 50 ms", () => {
    const filtered = filterLongAnimationFrames([
      { startTime: 10, duration: 49.9, blockingDuration: 0 },
      { startTime: 100, duration: 50, blockingDuration: 0 },
      { startTime: 300, duration: 112, blockingDuration: 62 },
    ]);
    expect(filtered).toEqual([
      { startTime: 100, duration: 50, blockingDuration: 0 },
      { startTime: 300, duration: 112, blockingDuration: 62 },
    ]);
  });

  test("summarizes paired route samples and flags budget breaches", () => {
    const samples: CwvRouteSample[] = [
      {
        route: "collie",
        lcpMs: 420,
        inpMs: 32,
        cls: 0.01,
        loafs: [{ startTime: 100, duration: 55, blockingDuration: 5 }],
      },
      {
        route: "collie",
        lcpMs: 380,
        inpMs: 24,
        cls: 0.02,
        loafs: [],
      },
      {
        route: "collie",
        lcpMs: 400,
        inpMs: 40,
        cls: 0.0,
        loafs: [],
      },
    ];
    const summary = summarizeRouteSamples("collie", samples);
    expect(summary.lcpMedianMs).toBe(400);
    expect(summary.inpMedianMs).toBe(32);
    expect(summary.clsMax).toBeCloseTo(0.02, 6);
    expect(summary.loafCount).toBe(1);
    expect(summary.loafMaxDurationMs).toBe(55);

    expect(evaluateCwvBudgets([summary], DEFAULT_CWV_BUDGETS).passed).toBe(true);

    const breach = evaluateCwvBudgets(
      [
        {
          ...summary,
          lcpMedianMs: 3100,
          clsMax: 0.25,
          loafMaxDurationMs: 450,
        },
      ],
      { maxLcpMs: 2500, maxCls: 0.1, maxLoafDurationMs: 300 },
    );
    expect(breach.passed).toBe(false);
    expect(breach.failures.map((f) => f.metric)).toEqual(["lcp", "cls", "loafMaxDurationMs"]);
  });

  test("computes paired A/B deltas between base and head summaries", () => {
    const base = summarizeRouteSamples("collie", [
      { route: "collie", lcpMs: 500, inpMs: 40, cls: 0.01, loafs: [] },
    ]);
    const head = summarizeRouteSamples("collie", [
      {
        route: "collie",
        lcpMs: 450,
        inpMs: 48,
        cls: 0.02,
        loafs: [{ startTime: 10, duration: 60, blockingDuration: 10 }],
      },
    ]);
    const comparison = comparePairedCwvRuns([base], [head]);
    expect(comparison.routes).toHaveLength(1);
    const delta = comparison.routes[0];
    expect(delta?.lcpDeltaMs).toBe(-50);
    expect(delta?.inpDeltaMs).toBe(8);
    expect(delta?.clsDelta).toBeCloseTo(0.01, 6);
    expect(delta?.loafCountDelta).toBe(1);
  });
});

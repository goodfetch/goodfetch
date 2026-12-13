import { describe, expect, test } from "vitest";
import {
  RELEASE_MINIMUM_TASKS,
  blockBootstrap,
  random,
  regression,
  type PairedTask,
} from "./statistics.ts";

function makePairedTasks(
  count: number,
  runVerified: number,
  baselineVerified: number,
): PairedTask[] {
  return Array.from({ length: count }, (_, index) => ({
    task: `task-${index + 1}`,
    run: { verified: runVerified, trials: 3 },
    baseline: { verified: baselineVerified, trials: 3 },
  }));
}

describe("64-bit PRNG and bootstrap resampling", () => {
  test("random produces deterministic sequences in [0, 1) for the same seed and diverges across seeds", () => {
    const a = random(42);
    const b = random(42);
    const c = random(43);

    const seqA = Array.from({ length: 16 }, () => a());
    const seqB = Array.from({ length: 16 }, () => b());
    const seqC = Array.from({ length: 16 }, () => c());

    expect(seqA).toEqual(seqB);
    expect(seqA).not.toEqual(seqC);
    for (const value of seqA) {
      expect(value).toBeGreaterThanOrEqual(0);
      expect(value).toBeLessThan(1);
    }
  });

  test("random distinguishes seeds beyond 32-bit unsigned range (64-bit state)", () => {
    const low = random(1n);
    const high = random(1n + (1n << 32n));

    const lowSeq = Array.from({ length: 8 }, () => low());
    const highSeq = Array.from({ length: 8 }, () => high());

    // A 32-bit PRNG (like mulberry32 with `seed >>> 0`) would collide on 1 vs 1 + 2^32.
    expect(lowSeq).not.toEqual(highSeq);
  });

  test("blockBootstrap is deterministic for identical seeds", () => {
    const values = [-20, 0, 10, -5, 15, 0, -10, 5, 0, 10];
    const first = blockBootstrap(values, { seed: 2026, resamples: 2_000 });
    const second = blockBootstrap(values, { seed: 2026, resamples: 2_000 });

    expect(first).toEqual(second);
    expect(first.ci[0]).toBeLessThanOrEqual(first.estimate);
    expect(first.ci[1]).toBeGreaterThanOrEqual(first.estimate);
  });
});

describe("non-inferiority N >= 59 release sample floor", () => {
  test("enforces RELEASE_MINIMUM_TASKS = 59 and fails closed on 58 tasks", () => {
    expect(RELEASE_MINIMUM_TASKS).toBe(59);

    const fiftyEight = makePairedTasks(58, 3, 3);
    const rejected = regression(fiftyEight, { delta: 10, seed: 42 });
    expect(rejected.outcome).toBe("insufficient-n");
    expect(rejected.n).toBe(58);

    const fiftyNine = makePairedTasks(59, 3, 3);
    const accepted = regression(fiftyNine, { delta: 10, seed: 42 });
    expect(accepted.outcome).toBe("passes");
    expect(accepted.n).toBe(59);
  });

  test("accepts explicit small-sample minimumTasks for unit tests", () => {
    const six = makePairedTasks(6, 1, 3);
    const regressed = regression(six, { delta: 10, seed: 42, minimumTasks: 5 });
    expect(regressed.outcome).toBe("fails");
    expect(regressed.n).toBe(6);
  });
});

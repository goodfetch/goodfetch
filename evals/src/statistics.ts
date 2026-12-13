// Standalone Evaluation statistics for `evals/` (ADR 0065): Wilson intervals,
// pass^k, rule-of-three zero-claim upper bound, and seeded block-bootstrap
// paired-difference regression in percentage points.

const MASK_64 = 0xffff_ffff_ffff_ffffn;
const DOUBLE_UNIT = 9_007_199_254_740_992; // 2^53

function rotl64(value: bigint, shift: bigint): bigint {
  return ((value << shift) | (value >> (64n - shift))) & MASK_64;
}

function nextSplitMix64(state: { value: bigint }): bigint {
  state.value = (state.value + 0x9e37_79b9_7f4a_7c15n) & MASK_64;
  let z = state.value;
  z = ((z ^ (z >> 30n)) * 0xbf58_476d_1ce4_e5b9n) & MASK_64;
  z = ((z ^ (z >> 27n)) * 0x94d0_49bb_1331_11ebn) & MASK_64;
  return (z ^ (z >> 31n)) & MASK_64;
}

function seedToUint64(seed: number | bigint): bigint {
  if (typeof seed === "bigint") {
    return BigInt.asUintN(64, seed);
  }
  if (!Number.isFinite(seed)) {
    throw new Error("a PRNG seed must be a finite number or bigint");
  }
  return BigInt.asUintN(64, BigInt(Math.trunc(seed)));
}

/** Seeded deterministic 64-bit xoshiro256** PRNG (seeded via SplitMix64) in [0, 1). */
export function random(seed: number | bigint): () => number {
  const splitMix = { value: seedToUint64(seed) };
  let s0 = nextSplitMix64(splitMix);
  let s1 = nextSplitMix64(splitMix);
  let s2 = nextSplitMix64(splitMix);
  let s3 = nextSplitMix64(splitMix);
  return () => {
    const result = (rotl64((s1 * 5n) & MASK_64, 7n) * 9n) & MASK_64;
    const t = (s1 << 17n) & MASK_64;
    s2 ^= s0;
    s3 ^= s1;
    s1 ^= s2;
    s0 ^= s3;
    s2 ^= t;
    s3 = rotl64(s3, 45n);
    return Number(result >> 11n) / DOUBLE_UNIT;
  };
}

function at(values: readonly number[], index: number): number {
  const value = values[index];
  if (value === undefined) {
    throw new Error(`invariant: index ${index} is inside the ${values.length} values`);
  }
  return value;
}

function horner(coefficients: readonly number[], x: number): number {
  return coefficients.reduce((sum, coefficient) => sum * x + coefficient, 0);
}

const acklamA = [
  -3.969_683_028_665_376e1, 2.209_460_984_245_205e2, -2.759_285_104_469_687e2,
  1.383_577_518_672_69e2, -3.066_479_806_614_716e1, 2.506_628_277_459_239,
];
const acklamB = [
  -5.447_609_879_822_406e1, 1.615_858_368_580_409e2, -1.556_989_798_598_866e2,
  6.680_131_188_771_972e1, -1.328_068_155_288_572e1, 1,
];
const acklamC = [
  -7.784_894_002_430_293e-3, -3.223_964_580_411_365e-1, -2.400_758_277_161_838,
  -2.549_732_539_343_734, 4.374_664_141_464_968, 2.938_163_982_698_783,
];
const acklamD = [
  7.784_695_709_041_462e-3, 3.224_671_290_700_398e-1, 2.445_134_137_142_996, 3.754_408_661_907_416,
  1,
];

/** Standard normal quantile by Acklam's approximation. */
export function normalQuantile(p: number): number {
  if (!(p > 0 && p < 1)) {
    throw new Error("a normal quantile needs 0 < p < 1");
  }
  const tail = (q: number): number => horner(acklamC, q) / horner(acklamD, q);
  if (p < 0.024_25) {
    return tail(Math.sqrt(-2 * Math.log(p)));
  }
  if (p > 1 - 0.024_25) {
    return -tail(Math.sqrt(-2 * Math.log(1 - p)));
  }
  const q = p - 0.5;
  return (horner(acklamA, q * q) * q) / horner(acklamB, q * q);
}

/** Seeded percentile block bootstrap of the mean of `values`. */
export function blockBootstrap(
  values: readonly number[],
  options: {
    readonly resamples?: number | undefined;
    readonly seed: number;
    readonly alpha?: number | undefined;
  },
): {
  readonly estimate: number;
  readonly ci: readonly [number, number];
  readonly resamples: number;
  readonly seed: number;
} {
  const { resamples = 10_000, seed, alpha = 0.05 } = options;
  if (values.length === 0) {
    throw new Error("a bootstrap needs at least one block");
  }
  const draw = random(seed);
  const means: number[] = [];
  for (let resample = 0; resample < resamples; resample += 1) {
    let sum = 0;
    for (let index = 0; index < values.length; index += 1) {
      sum += at(values, Math.floor(draw() * values.length));
    }
    means.push(sum / values.length);
  }
  means.sort((left, right) => left - right);
  const percentile = (q: number): number =>
    at(means, Math.min(resamples - 1, Math.max(0, Math.floor(q * resamples))));
  const estimate = values.reduce((sum, value) => sum + value, 0) / values.length;
  return {
    estimate,
    ci: [percentile(alpha / 2), percentile(1 - alpha / 2)],
    resamples,
    seed,
  };
}

/** A rate and its confidence interval. */
export interface Interval {
  readonly rate: number;
  readonly ci: readonly [number, number];
}

/** Wilson score interval for `verified` of `trials`. */
export function wilson(verified: number, trials: number, confidence = 0.95): Interval {
  if (!(trials > 0) || verified < 0 || verified > trials) {
    throw new Error(
      `a Wilson interval needs 0 <= verified <= trials and trials > 0, not ${verified} of ${trials}`,
    );
  }
  const z = normalQuantile(1 - (1 - confidence) / 2);
  const rate = verified / trials;
  const shrink = 1 + (z * z) / trials;
  const centre = (rate + (z * z) / (2 * trials)) / shrink;
  const half =
    (z / shrink) * Math.sqrt((rate * (1 - rate)) / trials + (z * z) / (4 * trials * trials));
  return { rate, ci: [Math.max(0, centre - half), Math.min(1, centre + half)] };
}

/** One task's trial count and oracle-verified count. */
export interface TaskTrials {
  readonly trials: number;
  readonly verified: number;
}

function choose(n: number, k: number): number {
  let ways = 1;
  for (let index = 0; index < k; index += 1) {
    ways = (ways * (n - index)) / (index + 1);
  }
  return ways;
}

/** pass^k: mean over tasks of C(verified, k) / C(trials, k). */
export function passK(tasks: readonly TaskTrials[], k: number): number {
  if (tasks.length === 0 || !(k >= 1)) {
    throw new Error("pass^k needs at least one task and k >= 1");
  }
  let sum = 0;
  for (const task of tasks) {
    if (task.trials < k) {
      throw new Error(`a task with ${task.trials} trials has fewer than ${k} trials`);
    }
    sum += choose(task.verified, k) / choose(task.trials, k);
  }
  return sum / tasks.length;
}

/** Highest failure rate still plausible at `confidence` after zero failures in `trials`. */
export function zeroBound(trials: number, confidence = 0.95): number {
  if (!(trials > 0)) {
    throw new Error("a zero count's bound needs at least one trial");
  }
  return 1 - (1 - confidence) ** (1 / trials);
}

/** Paired task counts against a baseline on the same pinned models. */
export interface PairedTask {
  readonly task: string;
  readonly run: TaskTrials;
  readonly baseline: TaskTrials;
}

/** Regression rule verdict. */
export type RegressionOutcome = "fails" | "passes" | "inconclusive" | "insufficient-n";

/** Regression statistic and verdict in percentage points. */
export interface Regression {
  readonly outcome: RegressionOutcome;
  readonly n: number;
  readonly estimatePp: number;
  readonly ciPp: readonly [number, number];
  readonly deltaPp: number;
}

/** Non-inferiority sample floor enforced by release Evaluation gates (spec #4665). */
export const RELEASE_MINIMUM_TASKS = 59;

/** Seeded block-bootstrap paired-difference regression in percentage points. */
export function regression(
  tasks: readonly PairedTask[],
  options: {
    readonly delta: number;
    readonly seed: number;
    readonly alpha?: number | undefined;
    readonly minimumTasks?: number | undefined;
  },
): Regression {
  const { delta, seed, alpha = 0.05, minimumTasks = RELEASE_MINIMUM_TASKS } = options;
  if (!Number.isInteger(minimumTasks) || minimumTasks < 1) {
    throw new Error(`minimumTasks must be a positive integer, not ${minimumTasks}`);
  }
  const differences = tasks.map(
    (task) =>
      100 * (task.run.verified / task.run.trials - task.baseline.verified / task.baseline.trials),
  );
  if (differences.length === 0) {
    throw new Error("the regression statistic needs at least one paired task");
  }
  const { estimate, ci } = blockBootstrap(differences, { seed, alpha });
  const outcome: RegressionOutcome =
    differences.length < minimumTasks
      ? "insufficient-n"
      : ci[1] < -delta
        ? "fails"
        : ci[0] > -delta
          ? "passes"
          : "inconclusive";
  return { outcome, n: differences.length, estimatePp: estimate, ciPp: ci, deltaPp: delta };
}

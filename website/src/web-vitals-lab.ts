// Paired Playwright + native browser PerformanceObserver lab helpers for the
// documentation website (ADR 0071, owner decision D7, zero Lighthouse CI).
// Computes LCP, INP, W3C session-window CLS, and Long Animation Frames (>= 50 ms).

export interface LayoutShiftSample {
  readonly startTime: number;
  readonly value: number;
  readonly hadRecentInput: boolean;
}

export interface EventTimingSample {
  readonly interactionId: number;
  readonly duration: number;
  readonly name: string;
}

export interface LoafSample {
  readonly startTime: number;
  readonly duration: number;
  readonly blockingDuration: number;
}

export interface CwvRouteSample {
  readonly route: string;
  readonly lcpMs: number | null;
  readonly inpMs: number | null;
  readonly cls: number;
  readonly loafs: readonly LoafSample[];
}

export interface CwvRouteSummary {
  readonly route: string;
  readonly samples: number;
  readonly lcpMedianMs: number | null;
  readonly inpMedianMs: number | null;
  readonly clsMax: number;
  readonly loafCount: number;
  readonly loafMaxDurationMs: number;
}

export interface CwvBudgets {
  readonly maxLcpMs: number;
  readonly maxInpMs: number;
  readonly maxCls: number;
  readonly maxLoafCountPerSample: number;
  readonly maxLoafDurationMs: number;
}

export type CwvMetricName = "lcp" | "inp" | "cls" | "loafCount" | "loafMaxDurationMs";

export interface CwvBudgetFailure {
  readonly route: string;
  readonly metric: CwvMetricName;
  readonly observed: number;
  readonly limit: number;
}

export interface CwvBudgetEvaluation {
  readonly passed: boolean;
  readonly failures: readonly CwvBudgetFailure[];
}

export interface PairedRouteDelta {
  readonly route: string;
  readonly lcpDeltaMs: number | null;
  readonly inpDeltaMs: number | null;
  readonly clsDelta: number;
  readonly loafCountDelta: number;
  readonly loafMaxDurationDeltaMs: number;
}

export interface PairedCwvComparison {
  readonly routes: readonly PairedRouteDelta[];
}

export const LOAF_THRESHOLD_MS = 50;

export const DEFAULT_CWV_BUDGETS: CwvBudgets = {
  maxLcpMs: 2500,
  maxInpMs: 200,
  maxCls: 0.1,
  maxLoafCountPerSample: 15,
  maxLoafDurationMs: 1500,
};

/**
 * Browser init script injected via `page.addInitScript` before navigation.
 * Registers native `PerformanceObserver` listeners for LCP, CLS, Event Timing (INP),
 * and Long Animation Frames (`long-animation-frame`) without external dependencies.
 */
export const WEB_VITALS_INIT_SCRIPT = `(() => {
  const store = {
    lcpMs: null,
    layoutShifts: [],
    events: [],
    loafs: [],
    supported: {
      lcp: false,
      cls: false,
      event: false,
      loaf: false,
    },
  };
  globalThis.goodfetchWebVitals = store;

  const observe = (type, opts, onEntry) => {
    try {
      const observer = new PerformanceObserver((list) => {
        for (const entry of list.getEntries()) {
          onEntry(entry);
        }
      });
      observer.observe({ type, buffered: true, ...opts });
      return true;
    } catch {
      return false;
    }
  };

  store.supported.lcp = observe("largest-contentful-paint", {}, (entry) => {
    if (typeof entry.startTime === "number") {
      store.lcpMs = entry.startTime;
    }
  });

  store.supported.cls = observe("layout-shift", {}, (entry) => {
    store.layoutShifts.push({
      startTime: Number(entry.startTime ?? 0),
      value: Number(entry.value ?? 0),
      hadRecentInput: Boolean(entry.hadRecentInput),
    });
  });

  store.supported.event = observe("event", { durationThreshold: 16 }, (entry) => {
    const interactionId = Number(entry.interactionId ?? 0);
    if (interactionId > 0) {
      store.events.push({
        interactionId,
        duration: Number(entry.duration ?? 0),
        name: String(entry.name ?? ""),
      });
    }
  });

  store.supported.loaf = observe("long-animation-frame", {}, (entry) => {
    store.loafs.push({
      startTime: Number(entry.startTime ?? 0),
      duration: Number(entry.duration ?? 0),
      blockingDuration: Number(entry.blockingDuration ?? 0),
    });
  });
})();`;

const CLS_MAX_SESSION_GAP_MS = 1000;
const CLS_MAX_SESSION_DURATION_MS = 5000;

/**
 * Computes Cumulative Layout Shift using the W3C session-window definition:
 * maximum sum of layout shifts without recent input within any session window
 * (at most 1 s gap between consecutive shifts and 5 s total window duration).
 */
export function computeSessionWindowCls(entries: readonly LayoutShiftSample[]): number {
  const shifts = entries
    .filter((entry) => !entry.hadRecentInput && Number.isFinite(entry.value) && entry.value > 0)
    .toSorted((a, b) => a.startTime - b.startTime);

  let maxScore = 0;
  let windowScore = 0;
  let windowStart = 0;
  let lastStart = 0;

  for (const shift of shifts) {
    const exceedsGap = windowScore > 0 && shift.startTime - lastStart > CLS_MAX_SESSION_GAP_MS;
    const exceedsWindow =
      windowScore > 0 && shift.startTime - windowStart > CLS_MAX_SESSION_DURATION_MS;
    if (windowScore === 0 || exceedsGap || exceedsWindow) {
      windowStart = shift.startTime;
      windowScore = shift.value;
    } else {
      windowScore += shift.value;
    }
    lastStart = shift.startTime;
    if (windowScore > maxScore) {
      maxScore = windowScore;
    }
  }
  return maxScore;
}

/**
 * Computes Interaction to Next Paint (INP) in milliseconds from buffered Event
 * Timing entries: takes the maximum event duration per non-zero `interactionId`,
 * then selects the 98th-percentile worst interaction latency.
 */
export function computeInpMs(entries: readonly EventTimingSample[]): number | null {
  const perInteraction = new Map<number, number>();
  for (const entry of entries) {
    if (entry.interactionId <= 0 || !Number.isFinite(entry.duration)) {
      continue;
    }
    const previous = perInteraction.get(entry.interactionId) ?? 0;
    if (entry.duration > previous) {
      perInteraction.set(entry.interactionId, entry.duration);
    }
  }
  if (perInteraction.size === 0) {
    return null;
  }
  const sorted = [...perInteraction.values()].toSorted((a, b) => b - a);
  const skip = Math.floor(sorted.length / 50);
  return sorted[Math.min(skip, sorted.length - 1)] ?? null;
}

/** Filters Long Animation Frame entries at or above `thresholdMs` (default 50 ms). */
export function filterLongAnimationFrames(
  entries: readonly LoafSample[],
  thresholdMs: number = LOAF_THRESHOLD_MS,
): LoafSample[] {
  return entries
    .filter((entry) => Number.isFinite(entry.duration) && entry.duration >= thresholdMs)
    .map((entry) => ({
      startTime: entry.startTime,
      duration: entry.duration,
      blockingDuration: entry.blockingDuration,
    }));
}

function median(values: readonly number[]): number | null {
  if (values.length === 0) {
    return null;
  }
  const sorted = [...values].toSorted((a, b) => a - b);
  const mid = Math.floor(sorted.length / 2);
  if (sorted.length % 2 === 1) {
    return sorted[mid] ?? null;
  }
  const left = sorted[mid - 1];
  const right = sorted[mid];
  if (left === undefined || right === undefined) {
    return null;
  }
  return (left + right) / 2;
}

/** Aggregates repeated CWV/LoAF samples for one route into a summary. */
export function summarizeRouteSamples(
  route: string,
  samples: readonly CwvRouteSample[],
): CwvRouteSummary {
  const lcpValues = samples
    .map((sample) => sample.lcpMs)
    .filter((v): v is number => v !== null && Number.isFinite(v));
  const inpValues = samples
    .map((sample) => sample.inpMs)
    .filter((v): v is number => v !== null && Number.isFinite(v));
  let clsMax = 0;
  let loafCount = 0;
  let loafMaxDurationMs = 0;

  for (const sample of samples) {
    if (sample.cls > clsMax) {
      clsMax = sample.cls;
    }
    const qualifyingLoafs = filterLongAnimationFrames(sample.loafs);
    loafCount += qualifyingLoafs.length;
    for (const loaf of qualifyingLoafs) {
      if (loaf.duration > loafMaxDurationMs) {
        loafMaxDurationMs = loaf.duration;
      }
    }
  }

  return {
    route,
    samples: samples.length,
    lcpMedianMs: median(lcpValues),
    inpMedianMs: median(inpValues),
    clsMax,
    loafCount,
    loafMaxDurationMs,
  };
}

/** Evaluates summarized CWV/LoAF route metrics against configured budgets. */
export function evaluateCwvBudgets(
  summaries: readonly CwvRouteSummary[],
  overrides: Partial<CwvBudgets> = {},
): CwvBudgetEvaluation {
  const budgets: CwvBudgets = { ...DEFAULT_CWV_BUDGETS, ...overrides };
  const failures: CwvBudgetFailure[] = [];

  for (const summary of summaries) {
    if (summary.lcpMedianMs !== null && summary.lcpMedianMs > budgets.maxLcpMs) {
      failures.push({
        route: summary.route,
        metric: "lcp",
        observed: summary.lcpMedianMs,
        limit: budgets.maxLcpMs,
      });
    }
    if (summary.inpMedianMs !== null && summary.inpMedianMs > budgets.maxInpMs) {
      failures.push({
        route: summary.route,
        metric: "inp",
        observed: summary.inpMedianMs,
        limit: budgets.maxInpMs,
      });
    }
    if (summary.clsMax > budgets.maxCls) {
      failures.push({
        route: summary.route,
        metric: "cls",
        observed: summary.clsMax,
        limit: budgets.maxCls,
      });
    }
    const avgLoafs = summary.samples > 0 ? summary.loafCount / summary.samples : summary.loafCount;
    if (avgLoafs > budgets.maxLoafCountPerSample) {
      failures.push({
        route: summary.route,
        metric: "loafCount",
        observed: avgLoafs,
        limit: budgets.maxLoafCountPerSample,
      });
    }
    if (summary.loafMaxDurationMs > budgets.maxLoafDurationMs) {
      failures.push({
        route: summary.route,
        metric: "loafMaxDurationMs",
        observed: summary.loafMaxDurationMs,
        limit: budgets.maxLoafDurationMs,
      });
    }
  }

  return { passed: failures.length === 0, failures };
}

/** Computes paired route-by-route deltas (`head - base`) across two lab runs. */
export function comparePairedCwvRuns(
  base: readonly CwvRouteSummary[],
  head: readonly CwvRouteSummary[],
): PairedCwvComparison {
  const baseByRoute = new Map(base.map((entry) => [entry.route, entry]));
  const routes: PairedRouteDelta[] = [];

  for (const headEntry of head) {
    const baseEntry = baseByRoute.get(headEntry.route);
    if (baseEntry === undefined) {
      continue;
    }
    routes.push({
      route: headEntry.route,
      lcpDeltaMs:
        headEntry.lcpMedianMs !== null && baseEntry.lcpMedianMs !== null
          ? headEntry.lcpMedianMs - baseEntry.lcpMedianMs
          : null,
      inpDeltaMs:
        headEntry.inpMedianMs !== null && baseEntry.inpMedianMs !== null
          ? headEntry.inpMedianMs - baseEntry.inpMedianMs
          : null,
      clsDelta: headEntry.clsMax - baseEntry.clsMax,
      loafCountDelta: headEntry.loafCount - baseEntry.loafCount,
      loafMaxDurationDeltaMs: headEntry.loafMaxDurationMs - baseEntry.loafMaxDurationMs,
    });
  }

  return { routes };
}

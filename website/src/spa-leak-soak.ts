// 100-route SPA memory-leak soak helpers (fuite-style retained DOM node,
// event listener, detached DOM node, and JS heap verification across Docusaurus
// client-side navigations).

export interface HeapMetricsSnapshot {
  readonly domNodes: number;
  readonly jsEventListeners: number;
  readonly detachedDomNodes: number;
  readonly jsHeapUsedBytes: number;
}

export interface LeakSoakBudgets {
  readonly maxDomNodesDelta: number;
  readonly maxJsEventListenersDelta: number;
  readonly maxDetachedDomNodesDelta: number;
  readonly maxJsHeapGrowthBytes: number;
}

export type LeakMetricName =
  | "domNodes"
  | "jsEventListeners"
  | "detachedDomNodes"
  | "jsHeapUsedBytes";

export interface LeakSoakFailure {
  readonly metric: LeakMetricName;
  readonly delta: number;
  readonly limit: number;
}

export interface LeakSoakEvaluation {
  readonly passed: boolean;
  readonly routesVisited: number;
  readonly deltas: HeapMetricsSnapshot;
  readonly failures: readonly LeakSoakFailure[];
}

export const DEFAULT_SOAK_ROUTE_COUNT = 100;

export const DEFAULT_LEAK_SOAK_BUDGETS: LeakSoakBudgets = {
  maxDomNodesDelta: 250,
  maxJsEventListenersDelta: 50,
  maxDetachedDomNodesDelta: 25,
  maxJsHeapGrowthBytes: 32 * 1024 * 1024,
};

/**
 * Deterministically selects `routeCount` routes from `sitemapPaths` for an SPA
 * navigation soak. When the sitemap has at least `routeCount` unique entries,
 * picks evenly spaced distinct routes across the whole sorted list; otherwise
 * cycles deterministically across all available routes.
 */
export function selectSoakRoutes(
  sitemapPaths: readonly string[],
  routeCount: number = DEFAULT_SOAK_ROUTE_COUNT,
): string[] {
  if (!Number.isInteger(routeCount) || routeCount < 1) {
    throw new RangeError(`routeCount must be a positive integer, got ${routeCount}`);
  }
  const unique = [...new Set(sitemapPaths)].toSorted((a, b) => a.localeCompare(b));
  if (unique.length === 0) {
    throw new Error("sitemapPaths must contain at least one route");
  }
  if (unique.length >= routeCount) {
    const selected: string[] = [];
    for (let i = 0; i < routeCount; i += 1) {
      const idx = Math.floor((i * unique.length) / routeCount);
      const route = unique[idx];
      if (route !== undefined) {
        selected.push(route);
      }
    }
    return selected;
  }
  const selected: string[] = [];
  for (let i = 0; i < routeCount; i += 1) {
    const route = unique[i % unique.length];
    if (route !== undefined) {
      selected.push(route);
    }
  }
  return selected;
}

/**
 * Evaluates post-GC baseline vs post-soak heap, DOM node, listener, and
 * detached DOM node snapshots against leak ceilings.
 */
export function evaluateLeakSoak(
  baseline: HeapMetricsSnapshot,
  final: HeapMetricsSnapshot,
  routesVisited: number,
  overrides: Partial<LeakSoakBudgets> = {},
): LeakSoakEvaluation {
  const budgets: LeakSoakBudgets = { ...DEFAULT_LEAK_SOAK_BUDGETS, ...overrides };
  const deltas: HeapMetricsSnapshot = {
    domNodes: final.domNodes - baseline.domNodes,
    jsEventListeners: final.jsEventListeners - baseline.jsEventListeners,
    detachedDomNodes: final.detachedDomNodes - baseline.detachedDomNodes,
    jsHeapUsedBytes: final.jsHeapUsedBytes - baseline.jsHeapUsedBytes,
  };

  const failures: LeakSoakFailure[] = [];
  if (deltas.domNodes > budgets.maxDomNodesDelta) {
    failures.push({
      metric: "domNodes",
      delta: deltas.domNodes,
      limit: budgets.maxDomNodesDelta,
    });
  }
  if (deltas.jsEventListeners > budgets.maxJsEventListenersDelta) {
    failures.push({
      metric: "jsEventListeners",
      delta: deltas.jsEventListeners,
      limit: budgets.maxJsEventListenersDelta,
    });
  }
  if (deltas.detachedDomNodes > budgets.maxDetachedDomNodesDelta) {
    failures.push({
      metric: "detachedDomNodes",
      delta: deltas.detachedDomNodes,
      limit: budgets.maxDetachedDomNodesDelta,
    });
  }
  if (deltas.jsHeapUsedBytes > budgets.maxJsHeapGrowthBytes) {
    failures.push({
      metric: "jsHeapUsedBytes",
      delta: deltas.jsHeapUsedBytes,
      limit: budgets.maxJsHeapGrowthBytes,
    });
  }

  return {
    passed: failures.length === 0,
    routesVisited,
    deltas,
    failures,
  };
}

// Resolves budget-derived runner grants under the reserved fingerprint-invariant
// `GOODFETCH_GATE_RUNTIME_GRANT_*` prefix (`S2`, spec #4312 / #4329), retaining
// bounded local defaults when invoked directly outside a gate.
import { availableParallelism } from "node:os";
import type { Environment } from "./visual-config.ts";

export const PLAYWRIGHT_WORKERS_ENV = "GOODFETCH_GATE_RUNTIME_GRANT_PLAYWRIGHT_WORKERS";
export const DOCS_PAGE_CONCURRENCY_ENV = "GOODFETCH_GATE_RUNTIME_GRANT_DOCS_PAGE_CONCURRENCY";
export const DOCS_AXE_CONCURRENCY_ENV = "GOODFETCH_GATE_RUNTIME_GRANT_DOCS_AXE_CONCURRENCY";
export const VITEST_WORKERS_ENV = "GOODFETCH_GATE_RUNTIME_GRANT_VITEST_WORKERS";

const DEFAULT_LOCAL_PLAYWRIGHT_WORKERS = 4;
const DEFAULT_CI_PLAYWRIGHT_WORKERS = 8;
const DEFAULT_LOCAL_VITEST_WORKERS = 4;
const DEFAULT_CI_VITEST_WORKERS = 8;
const DEFAULT_DOCS_PAGE_CONCURRENCY = 4;
const DEFAULT_DOCS_AXE_CONCURRENCY = 2;

function parsePositiveInteger(raw: string | undefined): number | undefined {
  if (raw === undefined) {
    return undefined;
  }
  const trimmed = raw.trim();
  if (!/^[1-9][0-9]*$/.test(trimmed)) {
    return undefined;
  }
  const parsed = Number.parseInt(trimmed, 10);
  return Number.isSafeInteger(parsed) && parsed >= 1 ? parsed : undefined;
}

function normalizeCpuCount(cpuCount: number): number {
  return Number.isFinite(cpuCount) && cpuCount >= 1 ? Math.floor(cpuCount) : 1;
}

/** Resolves Playwright worker count from its reserved-prefix grant or CPU-bounded default. */
export function resolvePlaywrightWorkers(
  env: Environment,
  cpuCount: number = availableParallelism(),
): number {
  const explicit = parsePositiveInteger(env[PLAYWRIGHT_WORKERS_ENV]);
  if (explicit !== undefined) {
    return explicit;
  }
  const fallback = env["CI"] ? DEFAULT_CI_PLAYWRIGHT_WORKERS : DEFAULT_LOCAL_PLAYWRIGHT_WORKERS;
  return Math.min(fallback, normalizeCpuCount(cpuCount));
}

/** Resolves Vitest maxWorkers from its reserved-prefix grant or CPU-bounded default. */
export function resolveVitestWorkers(
  env: Environment,
  cpuCount: number = availableParallelism(),
): number {
  const explicit = parsePositiveInteger(env[VITEST_WORKERS_ENV]);
  if (explicit !== undefined) {
    return explicit;
  }
  const fallback = env["CI"] ? DEFAULT_CI_VITEST_WORKERS : DEFAULT_LOCAL_VITEST_WORKERS;
  return Math.min(fallback, normalizeCpuCount(cpuCount));
}

/** Resolves docs-site tab concurrency per Playwright worker from its grant or CPU-bounded default. */
export function resolveDocsPageConcurrency(
  env: Environment,
  cpuCount: number = availableParallelism(),
): number {
  const explicit = parsePositiveInteger(env[DOCS_PAGE_CONCURRENCY_ENV]);
  if (explicit !== undefined) {
    return explicit;
  }
  const cores = normalizeCpuCount(cpuCount);
  const workers = resolvePlaywrightWorkers(env, cores);
  return Math.min(DEFAULT_DOCS_PAGE_CONCURRENCY, Math.max(1, Math.floor(cores / workers)));
}

/** Resolves docs-site axe tab concurrency per Playwright worker from its grant or CPU-bounded default. */
export function resolveDocsAxeConcurrency(
  env: Environment,
  cpuCount: number = availableParallelism(),
): number {
  const explicit = parsePositiveInteger(env[DOCS_AXE_CONCURRENCY_ENV]);
  if (explicit !== undefined) {
    return explicit;
  }
  const cores = normalizeCpuCount(cpuCount);
  const workers = resolvePlaywrightWorkers(env, cores);
  return Math.min(DEFAULT_DOCS_AXE_CONCURRENCY, Math.max(1, Math.floor(cores / workers)));
}

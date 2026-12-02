// Resolves budget-derived runner grants under the reserved fingerprint-invariant
// `GOODFETCH_GATE_RUNTIME_GRANT_*` prefix (`S2`, spec #4312 / #4329), retaining
// bounded local defaults when invoked directly outside a gate.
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

/** Resolves Playwright worker count from its reserved-prefix grant or bounded local default. */
export function resolvePlaywrightWorkers(env: Environment): number {
  return (
    parsePositiveInteger(env[PLAYWRIGHT_WORKERS_ENV]) ??
    (env["CI"] ? DEFAULT_CI_PLAYWRIGHT_WORKERS : DEFAULT_LOCAL_PLAYWRIGHT_WORKERS)
  );
}

/** Resolves Vitest maxWorkers from its reserved-prefix grant or bounded local default. */
export function resolveVitestWorkers(env: Environment): number {
  return (
    parsePositiveInteger(env[VITEST_WORKERS_ENV]) ??
    (env["CI"] ? DEFAULT_CI_VITEST_WORKERS : DEFAULT_LOCAL_VITEST_WORKERS)
  );
}

/** Resolves docs-site tab concurrency per Playwright worker from its grant or bounded default. */
export function resolveDocsPageConcurrency(env: Environment): number {
  return parsePositiveInteger(env[DOCS_PAGE_CONCURRENCY_ENV]) ?? DEFAULT_DOCS_PAGE_CONCURRENCY;
}

/** Resolves docs-site axe tab concurrency per Playwright worker from its grant or bounded default. */
export function resolveDocsAxeConcurrency(env: Environment): number {
  return parsePositiveInteger(env[DOCS_AXE_CONCURRENCY_ENV]) ?? DEFAULT_DOCS_AXE_CONCURRENCY;
}

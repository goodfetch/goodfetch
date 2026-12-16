// Multi-Run inspection, stopping, and Needs you ordering (ADR 0081, #4833).
// Composes existing catalog operations (`run.list`, `run.report`, `run.stop`)
// without inventing hidden retries or leaking inaccessible Run data.
import type { Connection } from "./connection.ts";
import {
  ConnectionLostError,
  DeadlineExceededError,
  CallCancelledError,
  type NeedsYouItem,
  type RunIndexRow,
  type RunList,
  type RunReport,
} from "./generated/index.ts";
import { collieWire } from "./generated/wire.ts";
import { isGoodfetchError, type GoodfetchError } from "./goodfetch-error.ts";
import { fromWire } from "./wire.ts";

/** Options for inspecting a list of Run IDs (`inspectRuns`). */
export interface InspectRunsOptions {
  /** Also read each ended Run's `RunReport` through `RunView.report()`. */
  readonly includeReport?: boolean | undefined;
  /** Cancels inspection; remaining IDs are classified as `cancelled` without sending more calls. */
  readonly signal?: AbortSignal | undefined;
}

/** Per-Run outcome reported by `inspectRuns`. */
export type InspectRunOutcome =
  | {
      readonly kind: "inspected";
      readonly runId: string;
      readonly row: RunIndexRow;
      readonly report?: RunReport | undefined;
      readonly reportError?: unknown | undefined;
    }
  | {
      readonly kind: "notFound";
      readonly runId: string;
    }
  | {
      readonly kind: "denied";
      readonly runId: string;
      readonly error: GoodfetchError;
    }
  | {
      readonly kind: "cancelled";
      readonly runId: string;
      readonly reason: unknown;
    }
  | {
      readonly kind: "failed";
      readonly runId: string;
      readonly error: unknown;
    };

/** One selected Run target for `stopRuns`. */
export interface StopRunTarget {
  readonly runId: string;
  /**
   * Continuity token (`runInstance`) from an authorized Run read. When set,
   * the applying owner checks continuity atomically with the stop so
   * discard-and-reuse leaves any replacement Run untouched.
   */
  readonly expectedInstance?: string | undefined;
  /** Optional safe-point stop timeout in milliseconds. */
  readonly timeout?: number | null | undefined;
}

/** Options for stopping selected Runs (`stopRuns`). */
export interface StopRunsOptions {
  /** Cancels remaining unsent stops and any stop currently in flight. */
  readonly signal?: AbortSignal | undefined;
}

/** Per-Run outcome reported by `stopRuns`. */
export type StopRunOutcome =
  | {
      readonly kind: "stopped";
      readonly runId: string;
      readonly report: RunReport;
    }
  | {
      readonly kind: "unsent";
      readonly runId: string;
      readonly reason: unknown;
    }
  | {
      readonly kind: "uncertain";
      readonly runId: string;
      readonly error: unknown;
    }
  | {
      readonly kind: "refused";
      readonly runId: string;
      readonly error: GoodfetchError;
      readonly continuityFailed: boolean;
    }
  | {
      readonly kind: "failed";
      readonly runId: string;
      readonly error: unknown;
    };

function isAborted(signal: AbortSignal | undefined): boolean {
  return signal?.aborted === true;
}

function isAuthorizationRefusal(error: unknown): error is GoodfetchError {
  if (!isGoodfetchError(error)) {
    return false;
  }
  return (
    error.code === "token_not_authorized" ||
    error.code === "unauthorized" ||
    error.code === "permission_denied"
  );
}

function isStopUncertain(error: unknown): boolean {
  if (
    error instanceof ConnectionLostError ||
    error instanceof DeadlineExceededError ||
    error instanceof CallCancelledError
  ) {
    return true;
  }
  return error instanceof DOMException && error.name === "AbortError";
}

function isStopRefusal(error: unknown): error is GoodfetchError {
  if (!isGoodfetchError(error)) {
    return false;
  }
  return (
    error.code === "run_conflict" || error.code === "run_not_found" || isAuthorizationRefusal(error)
  );
}

/**
 * Inspects each Run ID in `runIds` using an authorized, filter-independent
 * `run.list` lookup (`run_ids`) — preserving `missing` and `erased` rows and
 * reporting `lifecycle`, `verdict`, and `completeness` separately with zero
 * Run starts. Empty input sends zero wire calls.
 */
export async function inspectRuns(
  connection: Connection,
  runIds: readonly string[],
  options: InspectRunsOptions = {},
): Promise<readonly InspectRunOutcome[]> {
  if (runIds.length === 0) {
    return [];
  }
  const { signal, includeReport = false } = options;
  if (isAborted(signal)) {
    return runIds.map((runId) => ({ kind: "cancelled", runId, reason: signal?.reason }));
  }

  let rowsById: Map<string, RunIndexRow>;
  try {
    const raw = await connection.call("run.list", { run_ids: [...runIds] }, { signal });
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- engine answers are trusted per protocol version (STYLE.md)
    const listed = fromWire(raw, collieWire.results["run.list"], collieWire.types) as RunList;
    rowsById = new Map(listed.runs.map((row) => [row.runId, row]));
  } catch (error) {
    if (isAborted(signal)) {
      return runIds.map((runId) => ({ kind: "cancelled", runId, reason: signal?.reason }));
    }
    if (isAuthorizationRefusal(error)) {
      return runIds.map((runId) => ({ kind: "denied", runId, error }));
    }
    return runIds.map((runId) => ({ kind: "failed", runId, error }));
  }

  const outcomes: InspectRunOutcome[] = [];
  for (const runId of runIds) {
    if (isAborted(signal)) {
      outcomes.push({ kind: "cancelled", runId, reason: signal?.reason });
      continue;
    }
    const row = rowsById.get(runId);
    if (row === undefined) {
      outcomes.push({ kind: "notFound", runId });
      continue;
    }
    if (!includeReport || row.lifecycle === "running") {
      outcomes.push({ kind: "inspected", runId, row });
      continue;
    }
    const view = await connection.openRun(runId);
    try {
      const report = await view.report({ signal });
      outcomes.push({ kind: "inspected", runId, row, report });
    } catch (reportError) {
      if (isAborted(signal)) {
        outcomes.push({ kind: "cancelled", runId, reason: signal?.reason });
      } else if (isAuthorizationRefusal(reportError)) {
        outcomes.push({ kind: "denied", runId, error: reportError });
      } else {
        outcomes.push({ kind: "inspected", runId, row, reportError });
      }
    } finally {
      await view.close();
    }
  }
  return outcomes;
}

/**
 * Stops each selected Run in `targets` without automatic transport resend
 * (`resend: false`), verifying `expectedInstance` atomically at the applying
 * owner when provided. Cancelling `signal` midway distinguishes `unsent`
 * targets from acknowledged `stopped` or `uncertain` stops, with zero starts
 * and zero retries.
 */
export async function stopRuns(
  connection: Connection,
  targets: readonly (string | StopRunTarget)[],
  options: StopRunsOptions = {},
): Promise<readonly StopRunOutcome[]> {
  if (targets.length === 0) {
    return [];
  }
  const { signal } = options;
  const outcomes: StopRunOutcome[] = [];
  for (const entry of targets) {
    const target: StopRunTarget = typeof entry === "string" ? { runId: entry } : entry;
    if (isAborted(signal)) {
      outcomes.push({ kind: "unsent", runId: target.runId, reason: signal?.reason });
      continue;
    }
    const view = await connection.openRun(target.runId);
    try {
      const report = await view.stop({
        expectedInstance: target.expectedInstance,
        timeout: target.timeout,
        signal,
        resend: false,
      });
      outcomes.push({ kind: "stopped", runId: target.runId, report });
    } catch (error) {
      if (isStopUncertain(error)) {
        outcomes.push({ kind: "uncertain", runId: target.runId, error });
      } else if (isStopRefusal(error)) {
        outcomes.push({
          kind: "refused",
          runId: target.runId,
          error,
          continuityFailed: error.code === "run_conflict",
        });
      } else {
        outcomes.push({ kind: "failed", runId: target.runId, error });
      }
    } finally {
      await view.close();
    }
  }
  return outcomes;
}

/**
 * Orders Needs you items by parsed instant (`since`) ascending, then `id`
 * ascending (ADR 0031 / #4833 AC4).
 */
export function sortNeedsYouItems<T extends Pick<NeedsYouItem, "id" | "since">>(
  items: readonly T[],
): T[] {
  return [...items].sort((left, right) => {
    const leftMs =
      left.since instanceof Date ? left.since.getTime() : Date.parse(String(left.since));
    const rightMs =
      right.since instanceof Date ? right.since.getTime() : Date.parse(String(right.since));
    if (leftMs !== rightMs) {
      return leftMs - rightMs;
    }
    return left.id < right.id ? -1 : left.id > right.id ? 1 : 0;
  });
}

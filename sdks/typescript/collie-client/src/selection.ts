// Multi-Run planning, review, start, inspection, stopping, and Needs you
// ordering (ADR 0081, #4832, #4833).
// Composes existing catalog operations (`run.start`, `recipe.start`,
// `catalog_run.start`, `run.list`, `run.report`, `run.stop`) without inventing
// hidden retries or leaking inaccessible Run data.
import type { Connection } from "./connection.ts";
import { errorOfReply } from "./errors.ts";
import {
  CallCancelledError,
  ConnectionLostError,
  DeadlineExceededError,
  ProgramError,
  collieErrorClasses,
  type CatalogTarget,
  type Recording,
  type RunIndexRow,
  type RunList,
  type RunReport,
} from "./generated/index.ts";
import type { RunSettings } from "./generated/settings.ts";
import { collieWire } from "./generated/wire.ts";
import {
  isEngineReplyError,
  isGoodfetchError,
  isLocalValidationError,
  markLocalValidation,
  type GoodfetchError,
} from "./goodfetch-error.ts";
import type { Limits } from "./limits.ts";
import type { Run } from "./run.ts";
import { fromWire } from "./wire.ts";

/** Maximum number of deduplicated Run IDs per `run.list` batch (ADR 0102). */
const RUN_LIST_REPORT_LIMIT = 256;

/** Options for inspecting a list of Run IDs (`inspectRuns`). */
export interface InspectRunsOptions {
  /** Also request each ended Run's stored `RunReport` in the batched `run.list` calls (ADR 0102). */
  readonly includeReport?: boolean | undefined;
  /** Cancels inspection; remaining batches are classified as `cancelled` without sending more calls. */
  readonly signal?: AbortSignal | undefined;
}

/** Per-Run outcome reported by `inspectRuns`. */
export type InspectRunOutcome =
  | {
      readonly kind: "inspected";
      readonly runId: string;
      readonly row: RunIndexRow;
      readonly report?: RunReport | undefined;
      readonly reportError?: unknown;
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

function dedupRunIds(runIds: readonly string[]): string[] {
  const seen = new Set<string>();
  const unique: string[] = [];
  for (const runId of runIds) {
    if (!seen.has(runId)) {
      seen.add(runId);
      unique.push(runId);
    }
  }
  return unique;
}

/**
 * Inspects each Run ID in `runIds` using bounded, authorized,
 * filter-independent `run.list` batches (at most 256 deduplicated IDs per
 * batch, ADR 0102) — preserving caller order, duplicate IDs, `missing` and
 * `erased` rows, and reporting `lifecycle`, `verdict`, and `completeness`
 * separately with zero Run starts and zero `run.report` calls. Empty input
 * sends zero wire calls.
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

  const unique = dedupRunIds(runIds);
  const resolved = new Map<string, InspectRunOutcome>();
  for (let offset = 0; offset < unique.length; offset += RUN_LIST_REPORT_LIMIT) {
    const remaining = unique.slice(offset);
    if (isAborted(signal)) {
      for (const runId of remaining) {
        resolved.set(runId, { kind: "cancelled", runId, reason: signal?.reason });
      }
      break;
    }
    const chunk = unique.slice(offset, offset + RUN_LIST_REPORT_LIMIT);
    const params = includeReport ? { run_ids: chunk, include_report: true } : { run_ids: chunk };
    let listed: RunList;
    try {
      const raw = await connection.call("run.list", params, { signal });
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- engine answers are trusted per protocol version (STYLE.md)
      listed = fromWire(raw, collieWire.results["run.list"], collieWire.types) as RunList;
    } catch (error) {
      for (const runId of remaining) {
        if (isAborted(signal)) {
          resolved.set(runId, { kind: "cancelled", runId, reason: signal?.reason });
        } else if (isAuthorizationRefusal(error)) {
          resolved.set(runId, { kind: "denied", runId, error });
        } else {
          resolved.set(runId, { kind: "failed", runId, error });
        }
      }
      break;
    }

    const rowsById = new Map(listed.runs.map((row) => [row.runId, row]));
    const reports = listed.reports;
    for (const runId of chunk) {
      const row = rowsById.get(runId);
      if (row === undefined) {
        resolved.set(runId, { kind: "notFound", runId });
        continue;
      }
      if (!includeReport || row.lifecycle === "running") {
        resolved.set(runId, { kind: "inspected", runId, row });
        continue;
      }
      const entry =
        reports !== undefined && Object.hasOwn(reports, runId) ? reports[runId] : undefined;
      if (entry === undefined) {
        resolved.set(runId, { kind: "inspected", runId, row });
      } else if (entry.status === "available") {
        resolved.set(runId, { kind: "inspected", runId, row, report: entry.report });
      } else {
        const reportError = errorOfReply(entry.error, collieErrorClasses);
        if (isAuthorizationRefusal(reportError)) {
          resolved.set(runId, { kind: "denied", runId, error: reportError });
        } else {
          resolved.set(runId, { kind: "inspected", runId, row, reportError });
        }
      }
    }
  }

  return runIds.map(
    (runId) => resolved.get(runId) ?? { kind: "cancelled", runId, reason: signal?.reason },
  );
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
export function sortNeedsYouItems<T extends { readonly id: string; readonly since: Date | string }>(
  items: readonly T[],
): T[] {
  return items.toSorted((left, right) => {
    const leftMs = left.since instanceof Date ? left.since.getTime() : Date.parse(left.since);
    const rightMs = right.since instanceof Date ? right.since.getTime() : Date.parse(right.since);
    if (leftMs !== rightMs) {
      return leftMs - rightMs;
    }
    return left.id < right.id ? -1 : left.id > right.id ? 1 : 0;
  });
}

/**
 * Lowercase Crockford Base32 alphabet for ULID encoding (no `i`, `l`, `o`,
 * `u`; every character is lowercase ASCII alphanumeric, matching
 * `RUN_ID_PATTERN`).
 */
const CROCKFORD = "0123456789abcdefghjkmnpqrstvwxyz";
const MASK_48 = (1n << 48n) - 1n;
const MASK_80 = (1n << 80n) - 1n;

let ulidLastMs = -1n;
let ulidLastRand = 0n;

function random80Bits(): bigint {
  const bytes = new Uint8Array(10);
  globalThis.crypto.getRandomValues(bytes);
  let value = 0n;
  for (const byte of bytes) {
    value = (value << 8n) | BigInt(byte);
  }
  return value;
}

/**
 * Generates a fresh, monotonic 26-character lowercase Crockford Base32 ULID
 * Run ID (`[0-9a-hjkmnp-tv-z]{26}`) for pre-assigning to a planned Run before
 * dispatch (ADR 0081).
 */
export function newPlannedRunId(): string {
  const nowMs = BigInt(Math.max(0, Date.now())) & MASK_48;
  let ms: bigint;
  let rand: bigint;
  if (ulidLastMs < 0n || nowMs > ulidLastMs) {
    ms = nowMs;
    rand = random80Bits();
  } else {
    ms = ulidLastMs;
    rand = (ulidLastRand + 1n) & MASK_80;
    if (rand === 0n) {
      ms = (ms + 1n) & MASK_48;
    }
  }
  ulidLastMs = ms;
  ulidLastRand = rand;

  const chars = Array.from<string>({ length: 26 });
  let ts = ms;
  for (let index = 9; index >= 0; index -= 1) {
    chars[index] = CROCKFORD[Number(ts & 31n)] ?? "0";
    ts >>= 5n;
  }
  let tail = rand;
  for (let index = 25; index >= 10; index -= 1) {
    chars[index] = CROCKFORD[Number(tail & 31n)] ?? "0";
    tail >>= 5n;
  }
  return chars.join("");
}

/** Which Run opener a selected entry starts (`run.start`, `recipe.start`, or `catalog_run.start`). */
export type SelectedRunKind =
  | {
      readonly kind: "run";
      readonly plan?: string | undefined;
      readonly acceptPluginChange?: readonly string[] | undefined;
    }
  | {
      readonly kind: "recipe";
      readonly recipe: string;
      /** Lets the Run outlive the program when started on a Daemon. */
      readonly detached?: boolean | undefined;
    }
  | {
      readonly kind: "catalogRun";
      readonly target: CatalogTarget;
      /** Lets the Run outlive the program when started on a Daemon. */
      readonly detached?: boolean | undefined;
    };

/** Isolated per-entry metadata carried by every Run or crawl entry in a selection. */
export interface IsolatedSelectionFields {
  /** Optional human-readable label displayed during review. */
  readonly label?: string | undefined;
  /** Isolated Session name bound to this entry. */
  readonly sessionName?: string | undefined;
  /** Isolated per-entry credential bindings or references. */
  readonly credentials?: Readonly<Record<string, string>> | undefined;
  /** Isolated set of approved Effect names/scopes rechecked right before dispatch. */
  readonly effectApprovals?: readonly string[] | ReadonlySet<string> | undefined;
}

/** Isolated configuration for one independent Run inside a `RunSelection`. */
export interface SelectedRunSpec extends IsolatedSelectionFields {
  /** Which opener (`run`, `recipe`, or `catalogRun`) to start. */
  readonly kind: SelectedRunKind;
  /** Tags carried by this Run. */
  readonly tags?: readonly string[] | undefined;
  /** Limits applied to this Run. */
  readonly limits?: Limits | undefined;
  /** Isolated per-Run settings override. */
  readonly settings?: RunSettings | undefined;
  /** Optional Response recording mode and path. */
  readonly recording?: Recording | undefined;
  /** Run lifetime timeout in ms (`null` for no timeout, `undefined` to inherit `timeout.run`). */
  readonly timeout?: number | null | undefined;
  /** Optional Group member pin in a Daemon group. */
  readonly groupMember?: string | undefined;
}

/** Deep-cloned isolated `SelectedRunSpec` stored in a `RunSelection` and snapshotted in `SelectionReview`. */
export interface IsolatedRunSpec extends SelectedRunSpec {
  readonly credentials: Readonly<Record<string, string>>;
  readonly effectApprovals: readonly string[];
}

/** One selected Run snapshot inside a `SelectionReview`. */
export interface PlannedRun {
  /** Zero-based position in the `RunSelection` when reviewed. */
  readonly position: number;
  /** Distinct pre-assigned ULID Run ID shown before dispatch. */
  readonly runId: string;
  /** Deep-cloned isolated Run specification snapshotted at review time. */
  readonly spec: IsolatedRunSpec;
}

/**
 * Immutable review snapshot of the selected entries in a `RunSelection`.
 *
 * Captures `(selectionId, revision)` together with the distinct planned Run IDs
 * of every selected entry. Any subsequent mutation to the `RunSelection` bumps
 * `revision` and causes starting with a stale review to fail unsent with
 * `invalid_params` and zero wire calls.
 */
export interface SelectionReview {
  readonly selectionId: string;
  readonly revision: number;
  readonly planned: readonly PlannedRun[];
}

/** Why a planned Run was never sent to the engine; its planned Run ID is not proof of acceptance. */
export type UnsentReason =
  | { readonly kind: "cancelled" }
  | { readonly kind: "permissionRevoked"; readonly reason: string }
  | { readonly kind: "effectApprovalRevoked"; readonly effect: string; readonly reason: string }
  | { readonly kind: "overloaded" }
  | { readonly kind: "queueExpired"; readonly waitedFor: string }
  | { readonly kind: "invalidInput" };

/** Result of a pre-dispatch authorization and Effect-approval recheck. */
export type DispatchDecision =
  | { readonly kind: "allow" }
  | { readonly kind: "deny"; readonly reason: UnsentReason };

/** Options governing dispatch of a reviewed `RunSelection`. */
export interface StartSelectionOptions {
  /** Maximum number of start calls dispatched concurrently (clamped to >= 1; default 1). */
  readonly maxConcurrency?: number | undefined;
  /** Cooperative cancellation signal. */
  readonly signal?: AbortSignal | undefined;
  /** Optional client-side wait/dispatch timeout in ms for each start RPC call. */
  readonly dispatchTimeout?: number | undefined;
  /**
   * Pre-dispatch hook invoked right when each entry becomes eligible (after any
   * `maxConcurrency` wait) to recheck permission and every Effect approval
   * before writing to the wire.
   */
  readonly authorize?:
    | ((planned: PlannedRun) => DispatchDecision | Promise<DispatchDecision>)
    | undefined;
}

/** Independent per-entry outcome reported by starting a reviewed `RunSelection`. */
export type StartRunOutcome = StartEntryOutcome<Run>;

/** Builds a client-side `invalid_params` `ProgramError` for selection mutations and review checks. */
export function invalidSelectionParams(
  operation: string,
  message: string,
  fix: string,
): ProgramError<"invalid_params"> {
  return markLocalValidation(
    new ProgramError(message, {
      code: "invalid_params",
      group: "program",
      retryable: false,
      operation,
      fix,
    }),
  );
}

/** Copies a credential map into a fresh isolated plain object. */
export function cloneCredentials(
  credentials: Readonly<Record<string, string>> | undefined,
): Readonly<Record<string, string>> {
  const copy: Record<string, string> = {};
  if (credentials !== undefined) {
    for (const [key, value] of Object.entries(credentials)) {
      copy[key] = value;
    }
  }
  return copy;
}

/** Copies Effect approvals into a fresh, deduplicated, sorted array. */
export function cloneEffectApprovals(
  approvals: readonly string[] | ReadonlySet<string> | undefined,
): readonly string[] {
  if (approvals === undefined) {
    return [];
  }
  return [...new Set(approvals)].toSorted();
}

/** Classification of a failed start call, shared with Foxhound's `CrawlSelection`. */
export type StartFailureClassification =
  | { readonly kind: "unsent"; readonly reason: UnsentReason }
  | { readonly kind: "refused"; readonly error: GoodfetchError }
  | { readonly kind: "uncertain" };

/**
 * Classifies a failed start call using the internal local-validation origin
 * marker (ADR 0095), protocol error codes, `waited_for`, engine-reply origin,
 * and whether the request was written to the wire.
 */
export function classifyStartError(
  error: unknown,
  dispatched: boolean,
  signalAborted: boolean,
): StartFailureClassification {
  if (isGoodfetchError(error)) {
    if (error.code === "connection_overloaded") {
      return { kind: "unsent", reason: { kind: "overloaded" } };
    }
    if (error.code === "deadline_exceeded") {
      const waitedFor = error.details["waited_for"];
      if (waitedFor === "calls_in_flight" || waitedFor === "hello") {
        return { kind: "unsent", reason: { kind: "queueExpired", waitedFor } };
      }
    }
    const fromEngine = isEngineReplyError(error);
    if (!fromEngine && !dispatched && isLocalValidationError(error)) {
      return { kind: "unsent", reason: { kind: "invalidInput" } };
    }
    if (!fromEngine && !dispatched && error.code === "call_cancelled") {
      return { kind: "unsent", reason: { kind: "cancelled" } };
    }
    if (fromEngine) {
      return { kind: "refused", error };
    }
  }
  if (
    !dispatched &&
    (signalAborted || (error instanceof DOMException && error.name === "AbortError"))
  ) {
    return { kind: "unsent", reason: { kind: "cancelled" } };
  }
  return { kind: "uncertain" };
}

/** Validates a review's `(selectionId, revision)` and Run ID uniqueness before any wire call. */
export function verifyReviewHeader(
  currentId: string,
  currentRevision: number,
  reviewId: string,
  reviewRevision: number,
  runIds: Iterable<string>,
): void {
  if (reviewId !== currentId) {
    throw invalidSelectionParams(
      "selection.start",
      "the review belongs to a different Run selection",
      "Call `review()` on this selection before starting it.",
    );
  }
  if (reviewRevision !== currentRevision) {
    throw invalidSelectionParams(
      "selection.start",
      `the selection changed after review (reviewed revision ${reviewRevision}, current revision ${currentRevision})`,
      "Review the modified selection again before starting it.",
    );
  }
  const seen = new Set<string>();
  for (const runId of runIds) {
    if (seen.has(runId)) {
      throw invalidSelectionParams(
        "selection.start",
        `duplicate planned Run ID \`${runId}\` in selection review`,
        "Assign a distinct planned Run ID to every selected entry.",
      );
    }
    seen.add(runId);
  }
}

interface StoredSelectionEntry<TSpec> {
  readonly runId: string;
  selected: boolean;
  spec: TSpec;
}

/**
 * Shared abstract base for `RunSelection` and Foxhound's `CrawlSelection`:
 * holds distinct planned ULID Run IDs, isolated entries, monotonic `revision`
 * tracking, and `(selectionId, revision)` review verification once.
 */
export abstract class BaseSelection<
  TInput extends IsolatedSelectionFields,
  TIsolated extends IsolatedSelectionFields & {
    readonly credentials: Readonly<Record<string, string>>;
    readonly effectApprovals: readonly string[];
  },
> {
  readonly #selectionId: string = newPlannedRunId();
  #revision = 0;
  readonly #entries: StoredSelectionEntry<TIsolated>[] = [];
  readonly #isolate: (spec: TInput) => TIsolated;
  readonly #clone: (spec: TIsolated) => TIsolated;

  protected constructor(
    isolate: (spec: TInput) => TIsolated,
    clone: (spec: TIsolated) => TIsolated,
  ) {
    this.#isolate = isolate;
    this.#clone = clone;
  }

  /** Unique identifier of this selection. */
  get selectionId(): string {
    return this.#selectionId;
  }

  /** Monotonic mutation revision; incremented on every edit. */
  get revision(): number {
    return this.#revision;
  }

  /** Total number of entries (both selected and deselected). */
  get length(): number {
    return this.#entries.length;
  }

  /** Appends a selected entry with a distinct pre-assigned ULID Run ID and returns its position. */
  add(spec: TInput): number {
    let runId = newPlannedRunId();
    while (this.#entries.some((entry) => entry.runId === runId)) {
      runId = newPlannedRunId();
    }
    const position = this.#entries.length;
    this.#entries.push({ runId, selected: true, spec: this.#isolate(spec) });
    this.#revision += 1;
    return position;
  }

  /**
   * Appends a selected entry using caller-supplied `runId`, throwing
   * `invalid_params` before mutating if `runId` is already assigned in this
   * selection.
   */
  addWithRunId(runId: string, spec: TInput): number {
    if (this.#entries.some((entry) => entry.runId === runId)) {
      throw invalidSelectionParams(
        "selection.add",
        `planned Run ID \`${runId}\` is already assigned in this selection`,
        "Assign a distinct Run ID to each position in the selection.",
      );
    }
    const position = this.#entries.length;
    this.#entries.push({ runId, selected: true, spec: this.#isolate(spec) });
    this.#revision += 1;
    return position;
  }

  /** Removes the entry at `position` and bumps `revision`. */
  remove(position: number): void {
    this.#requirePosition("selection.remove", position);
    this.#entries.splice(position, 1);
    this.#revision += 1;
  }

  /** Marks the entry at `position` as selected and bumps `revision`. */
  select(position: number): void {
    const entry = this.#requireEntry("selection.select", position);
    entry.selected = true;
    this.#revision += 1;
  }

  /** Marks the entry at `position` as deselected and bumps `revision`. */
  deselect(position: number): void {
    const entry = this.#requireEntry("selection.deselect", position);
    entry.selected = false;
    this.#revision += 1;
  }

  /** Whether the entry at `position` is currently selected. */
  isSelected(position: number): boolean | undefined {
    return this.#entries[position]?.selected;
  }

  /** Returns the planned Run ID assigned to `position`, if present. */
  plannedRunId(position: number): string | undefined {
    return this.#entries[position]?.runId;
  }

  /** Replaces the isolated Effect approvals for `position` and bumps `revision`. */
  setEffectApprovals(position: number, approvals: readonly string[] | ReadonlySet<string>): void {
    const entry = this.#requireEntry("selection.set_effect_approvals", position);
    entry.spec = { ...entry.spec, effectApprovals: cloneEffectApprovals(approvals) };
    this.#revision += 1;
  }

  /** Replaces the isolated credentials map for `position` and bumps `revision`. */
  setCredentials(position: number, credentials: Readonly<Record<string, string>>): void {
    const entry = this.#requireEntry("selection.set_credentials", position);
    entry.spec = { ...entry.spec, credentials: cloneCredentials(credentials) };
    this.#revision += 1;
  }

  /** Replaces the isolated Session name for `position` and bumps `revision`. */
  setSessionName(position: number, sessionName: string | undefined): void {
    const entry = this.#requireEntry("selection.set_session_name", position);
    entry.spec = { ...entry.spec, sessionName };
    this.#revision += 1;
  }

  /** Snapshots all currently selected entries with `(selectionId, revision)` and their distinct planned Run IDs. */
  review(): {
    readonly selectionId: string;
    readonly revision: number;
    readonly planned: readonly {
      readonly position: number;
      readonly runId: string;
      readonly spec: TIsolated;
    }[];
  } {
    const planned: {
      readonly position: number;
      readonly runId: string;
      readonly spec: TIsolated;
    }[] = [];
    for (let position = 0; position < this.#entries.length; position += 1) {
      const entry = this.#entries[position];
      if (entry !== undefined && entry.selected) {
        planned.push({
          position,
          runId: entry.runId,
          spec: this.#clone(entry.spec),
        });
      }
    }
    return {
      selectionId: this.#selectionId,
      revision: this.#revision,
      planned,
    };
  }

  /** Checks that `review` matches this selection's `(selectionId, revision)` and carries distinct planned Run IDs. */
  verifyReview(review: {
    readonly selectionId: string;
    readonly revision: number;
    readonly planned: readonly { readonly runId: string }[];
  }): void {
    verifyReviewHeader(
      this.#selectionId,
      this.#revision,
      review.selectionId,
      review.revision,
      review.planned.map((entry) => entry.runId),
    );
  }

  #requirePosition(operation: string, position: number): void {
    if (!Number.isInteger(position) || position < 0 || position >= this.#entries.length) {
      throw invalidSelectionParams(
        operation,
        `selection position ${position} is out of range (length ${this.#entries.length})`,
        "Pass a valid zero-based entry position from this selection.",
      );
    }
  }

  #requireEntry(operation: string, position: number): StoredSelectionEntry<TIsolated> {
    this.#requirePosition(operation, position);
    const entry = this.#entries[position];
    if (entry === undefined) {
      throw invalidSelectionParams(
        operation,
        `selection position ${position} is out of range (length ${this.#entries.length})`,
        "Pass a valid zero-based entry position from this selection.",
      );
    }
    return entry;
  }
}

/** Per-entry outcome shape shared by `StartRunOutcome` and Foxhound's `StartCrawlOutcome`. */
export type StartEntryOutcome<TRun> =
  | {
      readonly kind: "started";
      readonly position: number;
      readonly runId: string;
      readonly run: TRun;
    }
  | {
      readonly kind: "unsent";
      readonly position: number;
      readonly runId: string;
      readonly reason: UnsentReason;
      readonly error?: unknown;
    }
  | {
      readonly kind: "refused";
      readonly position: number;
      readonly runId: string;
      readonly error: GoodfetchError;
    }
  | {
      readonly kind: "uncertain";
      readonly position: number;
      readonly runId: string;
      readonly error: unknown;
    };

/**
 * Dispatches one reviewed selection entry with pre-dispatch cancellation and
 * authorization rechecks, `onDispatch` tracking, and exact outcome
 * classification (`started`, `unsent`, `refused`, `uncertain`).
 */
export async function dispatchSelectionEntry<
  TPlanned extends { readonly position: number; readonly runId: string },
  TRun,
>(
  planned: TPlanned,
  options: {
    readonly signal?: AbortSignal | undefined;
    readonly authorize?:
      | ((planned: TPlanned) => DispatchDecision | Promise<DispatchDecision>)
      | undefined;
  },
  send: (onDispatch: () => void) => Promise<TRun>,
): Promise<StartEntryOutcome<TRun>> {
  if (isAborted(options.signal)) {
    return {
      kind: "unsent",
      position: planned.position,
      runId: planned.runId,
      reason: { kind: "cancelled" },
    };
  }
  if (options.authorize !== undefined) {
    const decision = await options.authorize(planned);
    if (decision.kind === "deny") {
      return {
        kind: "unsent",
        position: planned.position,
        runId: planned.runId,
        reason: decision.reason,
      };
    }
  }
  let dispatched = false;
  try {
    const run = await send(() => {
      dispatched = true;
    });
    return {
      kind: "started",
      position: planned.position,
      runId: planned.runId,
      run,
    };
  } catch (error) {
    const classified = classifyStartError(error, dispatched, isAborted(options.signal));
    switch (classified.kind) {
      case "unsent":
        return {
          kind: "unsent",
          position: planned.position,
          runId: planned.runId,
          reason: classified.reason,
          error,
        };
      case "refused":
        return {
          kind: "refused",
          position: planned.position,
          runId: planned.runId,
          error: classified.error,
        };
      case "uncertain":
        return {
          kind: "uncertain",
          position: planned.position,
          runId: planned.runId,
          error,
        };
      default: {
        const exhaustive: never = classified;
        return exhaustive;
      }
    }
  }
}

/**
 * Runs `task` across `items` with bounded `maxConcurrency`, preserving input
 * order and passing through cooperative cancellation before slots open.
 */
export async function runSelectionWithConcurrency<TItem, TOutcome>(
  items: readonly TItem[],
  maxConcurrency: number | undefined,
  signal: AbortSignal | undefined,
  makeCancelled: (item: TItem) => TOutcome,
  task: (item: TItem) => Promise<TOutcome>,
): Promise<readonly TOutcome[]> {
  if (items.length === 0) {
    return [];
  }
  const limit = Math.max(1, Math.trunc(maxConcurrency ?? 1));
  if (limit === 1) {
    const outcomes: TOutcome[] = [];
    for (const item of items) {
      if (isAborted(signal)) {
        outcomes.push(makeCancelled(item));
      } else {
        outcomes.push(await task(item));
      }
    }
    return outcomes;
  }

  const outcomes = Array.from<TOutcome>({ length: items.length });
  let nextIndex = 0;
  const runSlot = async (): Promise<void> => {
    for (;;) {
      const index = nextIndex;
      if (index >= items.length) {
        return;
      }
      nextIndex += 1;
      const item = items[index];
      if (item === undefined) {
        return;
      }
      outcomes[index] = isAborted(signal) ? makeCancelled(item) : await task(item);
    }
  };
  const slotCount = Math.min(limit, items.length);
  await Promise.all(Array.from({ length: slotCount }, () => runSlot()));
  return outcomes;
}

function cloneSelectedRunKind(kind: SelectedRunKind): SelectedRunKind {
  switch (kind.kind) {
    case "run":
      return {
        kind: "run",
        ...(kind.plan === undefined ? {} : { plan: kind.plan }),
        ...(kind.acceptPluginChange === undefined
          ? {}
          : { acceptPluginChange: [...kind.acceptPluginChange] }),
      };
    case "recipe":
      return {
        kind: "recipe",
        recipe: kind.recipe,
        ...(kind.detached === undefined ? {} : { detached: kind.detached }),
      };
    case "catalogRun":
      return {
        kind: "catalogRun",
        target: structuredClone(kind.target),
        ...(kind.detached === undefined ? {} : { detached: kind.detached }),
      };
    default: {
      const exhaustive: never = kind;
      return exhaustive;
    }
  }
}

function isolateRunSpec(spec: SelectedRunSpec): IsolatedRunSpec {
  return {
    kind: cloneSelectedRunKind(spec.kind),
    ...(spec.label === undefined ? {} : { label: spec.label }),
    ...(spec.tags === undefined ? {} : { tags: [...spec.tags] }),
    ...(spec.limits === undefined ? {} : { limits: structuredClone(spec.limits) }),
    ...(spec.settings === undefined ? {} : { settings: structuredClone(spec.settings) }),
    ...(spec.recording === undefined ? {} : { recording: structuredClone(spec.recording) }),
    ...(spec.timeout === undefined ? {} : { timeout: spec.timeout }),
    ...(spec.groupMember === undefined ? {} : { groupMember: spec.groupMember }),
    ...(spec.sessionName === undefined ? {} : { sessionName: spec.sessionName }),
    credentials: cloneCredentials(spec.credentials),
    effectApprovals: cloneEffectApprovals(spec.effectApprovals),
  };
}

/**
 * Editable selection of independent Runs reviewed before dispatch (ADR 0081).
 *
 * Every entry receives its own distinct pre-assigned ULID Run ID and deeply
 * isolated `SelectedRunSpec`. Every mutation bumps `revision`, invalidating
 * earlier `SelectionReview` snapshots until reviewed again.
 */
export class RunSelection extends BaseSelection<SelectedRunSpec, IsolatedRunSpec> {
  constructor() {
    super(isolateRunSpec, isolateRunSpec);
  }

  /**
   * Starts every selected Run in `review` over `connection` with automatic
   * transport replay suppressed (`resend: false`), returning one
   * `StartRunOutcome` per reviewed entry in position order.
   *
   * Rejects with `invalid_params` and zero wire calls if `review` is stale or
   * belongs to another selection.
   */
  async start(
    review: SelectionReview,
    connection: Connection,
    options: StartSelectionOptions = {},
  ): Promise<readonly StartRunOutcome[]> {
    this.verifyReview(review);
    return runSelectionWithConcurrency(
      review.planned,
      options.maxConcurrency,
      options.signal,
      (planned): StartRunOutcome => ({
        kind: "unsent",
        position: planned.position,
        runId: planned.runId,
        reason: { kind: "cancelled" },
      }),
      (planned) =>
        dispatchSelectionEntry(planned, options, (onDispatch) => {
          const common = {
            runId: planned.runId,
            tags: planned.spec.tags,
            limits: planned.spec.limits,
            settings: planned.spec.settings,
            recording: planned.spec.recording,
            timeout: planned.spec.timeout,
            groupMember: planned.spec.groupMember,
            signal: options.signal,
            resend: false,
            dispatchTimeout: options.dispatchTimeout,
            onDispatch,
          };
          switch (planned.spec.kind.kind) {
            case "run":
              return connection.start({
                ...common,
                plan: planned.spec.kind.plan,
                acceptPluginChange: planned.spec.kind.acceptPluginChange,
              });
            case "recipe":
              return connection.startRecipe(planned.spec.kind.recipe, {
                ...common,
                detached: planned.spec.kind.detached,
              });
            case "catalogRun":
              return connection.startCatalogRun(planned.spec.kind.target, {
                ...common,
                detached: planned.spec.kind.detached,
              });
            default: {
              const exhaustive: never = planned.spec.kind;
              return exhaustive;
            }
          }
        }),
    );
  }
}

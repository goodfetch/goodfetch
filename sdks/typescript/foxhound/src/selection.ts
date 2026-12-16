// Multi-Run review and start for Foxhound crawl Runs (`crawl.start`, ADR 0081, #4832).
import type { DispatchDecision, Recording } from "@goodfetch/collie-client";
import {
  BaseSelection,
  cloneCredentials,
  cloneEffectApprovals,
  dispatchSelectionEntry,
  runSelectionWithConcurrency,
  type IsolatedSelectionFields,
  type StartEntryOutcome,
} from "@goodfetch/collie-client/runtime";
import { Crawl } from "./crawl.ts";
import type { CrawlRun } from "./crawl-run.ts";
import type {
  CodeFreeCrawl,
  Foxhound,
  FoxhoundLimits,
  StartCodeFreeCrawlOptions,
  StartCrawlOptions,
} from "./foxhound.ts";
import type { CrawlSettings, Seed } from "./generated/index.ts";
import type { CrawlWorkers } from "./workers.ts";

/** Isolated configuration for one independent crawl Run inside a `CrawlSelection`. */
export interface SelectedCrawlSpec extends IsolatedSelectionFields {
  /** Crawl definition: a `Crawl` with handlers or a code-free `CodeFreeCrawl`. */
  readonly crawl: Crawl | CodeFreeCrawl;
  /** What the crawl starts from, at least one seed. */
  readonly seeds: readonly [Seed, ...Seed[]];
  /** Whether the crawl Run outlives the Connection (`detached` on a Daemon, code-free crawls). */
  readonly detached?: boolean | undefined;
  /** Optional Checkpoint path on the engine's machine. */
  readonly checkpoint?: string | undefined;
  /** Tags carried by this crawl Run. */
  readonly tags?: readonly string[] | undefined;
  /** Limits applied to this crawl Run. */
  readonly limits?: FoxhoundLimits | undefined;
  /** Isolated per-Run crawl settings. */
  readonly settings?: CrawlSettings | undefined;
  /** Optional Response recording mode and path. */
  readonly recording?: Recording | undefined;
  /** Run lifetime timeout in ms (`null` for none, `undefined` to inherit `timeout.run`). */
  readonly timeout?: number | null | undefined;
  /** Optional worker-process configuration for handler-driven crawls. */
  readonly workers?: number | CrawlWorkers | undefined;
}

/** Deep-cloned isolated `SelectedCrawlSpec` stored in a `CrawlSelection` and snapshotted in `CrawlSelectionReview`. */
export interface IsolatedCrawlSpec extends SelectedCrawlSpec {
  readonly credentials: Readonly<Record<string, string>>;
  readonly effectApprovals: readonly string[];
}

/** One selected crawl Run snapshot inside a `CrawlSelectionReview`. */
export interface PlannedCrawl {
  readonly position: number;
  readonly runId: string;
  readonly spec: IsolatedCrawlSpec;
}

/** Immutable review snapshot of the selected entries in a `CrawlSelection`. */
export interface CrawlSelectionReview {
  readonly selectionId: string;
  readonly revision: number;
  readonly planned: readonly PlannedCrawl[];
}

/** Options governing dispatch of a reviewed `CrawlSelection`. */
export interface StartCrawlSelectionOptions {
  /** Maximum number of `crawl.start` calls dispatched concurrently (clamped to >= 1; default 1). */
  readonly maxConcurrency?: number | undefined;
  /** Cooperative cancellation signal. */
  readonly signal?: AbortSignal | undefined;
  /** Optional client-side wait/dispatch timeout in ms for each `crawl.start` call. */
  readonly dispatchTimeout?: number | undefined;
  /** Pre-dispatch hook invoked right when each entry becomes eligible to recheck permission and Effect approvals. */
  readonly authorize?:
    | ((planned: PlannedCrawl) => DispatchDecision | Promise<DispatchDecision>)
    | undefined;
}

/** Independent per-entry outcome reported by starting a reviewed `CrawlSelection`. */
export type StartCrawlOutcome = StartEntryOutcome<CrawlRun>;

function cloneSeeds(seeds: readonly [Seed, ...Seed[]]): readonly [Seed, ...Seed[]] {
  const cloned = seeds.map((entry) => structuredClone(entry));
  const [first, ...rest] = cloned;
  if (first === undefined) {
    return seeds;
  }
  return [first, ...rest];
}

function isolateCrawlSpec(spec: SelectedCrawlSpec): IsolatedCrawlSpec {
  return {
    crawl: spec.crawl instanceof Crawl ? spec.crawl : structuredClone(spec.crawl),
    seeds: cloneSeeds(spec.seeds),
    ...(spec.label === undefined ? {} : { label: spec.label }),
    ...(spec.detached === undefined ? {} : { detached: spec.detached }),
    ...(spec.checkpoint === undefined ? {} : { checkpoint: spec.checkpoint }),
    ...(spec.tags === undefined ? {} : { tags: [...spec.tags] }),
    ...(spec.limits === undefined ? {} : { limits: structuredClone(spec.limits) }),
    ...(spec.settings === undefined ? {} : { settings: structuredClone(spec.settings) }),
    ...(spec.recording === undefined ? {} : { recording: structuredClone(spec.recording) }),
    ...(spec.timeout === undefined ? {} : { timeout: spec.timeout }),
    ...(spec.workers === undefined ? {} : { workers: structuredClone(spec.workers) }),
    ...(spec.sessionName === undefined ? {} : { sessionName: spec.sessionName }),
    credentials: cloneCredentials(spec.credentials),
    effectApprovals: cloneEffectApprovals(spec.effectApprovals),
  };
}

/**
 * Editable selection of independent Foxhound crawl Runs reviewed before
 * dispatch (ADR 0081).
 */
export class CrawlSelection extends BaseSelection<SelectedCrawlSpec, IsolatedCrawlSpec> {
  constructor() {
    super(isolateCrawlSpec, isolateCrawlSpec);
  }

  /**
   * Starts every selected crawl Run in `review` over `foxhound` with automatic
   * transport replay suppressed (`resend: false`), returning one
   * `StartCrawlOutcome` per reviewed entry in position order.
   */
  async start(
    review: CrawlSelectionReview,
    foxhound: Foxhound,
    options: StartCrawlSelectionOptions = {},
  ): Promise<readonly StartCrawlOutcome[]> {
    this.verifyReview(review);
    return runSelectionWithConcurrency(
      review.planned,
      options.maxConcurrency,
      options.signal,
      (planned): StartCrawlOutcome => ({
        kind: "unsent",
        position: planned.position,
        runId: planned.runId,
        reason: { kind: "cancelled" },
      }),
      (planned) =>
        dispatchSelectionEntry(planned, options, (onDispatch) => {
          const base = {
            seeds: planned.spec.seeds,
            runId: planned.runId,
            checkpoint: planned.spec.checkpoint,
            tags: planned.spec.tags,
            limits: planned.spec.limits,
            settings: planned.spec.settings,
            recording: planned.spec.recording,
            timeout: planned.spec.timeout,
            signal: options.signal,
            resend: false,
            dispatchTimeout: options.dispatchTimeout,
            onDispatch,
          };
          if (planned.spec.crawl instanceof Crawl) {
            const crawlOptions: StartCrawlOptions = {
              ...base,
              workers: planned.spec.workers,
            };
            return foxhound.startCrawl(planned.spec.crawl, crawlOptions);
          }
          const codeFreeOptions: StartCodeFreeCrawlOptions = {
            ...base,
            detached: planned.spec.detached,
          };
          return foxhound.startCrawl(planned.spec.crawl, codeFreeOptions);
        }),
    );
  }
}

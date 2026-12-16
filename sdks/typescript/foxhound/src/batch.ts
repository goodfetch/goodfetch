// Indexed batch execution and delivery-cursor resume (`batch.start`,
// `batch.append`, `batch.deliver`, `batch.snapshot`, `batch.retry`; ADR 0103,
// spec #4753, #4819, #4820): starts a batch with an immutable `InputPosition`
// per accepted input, appends while intake is open, reads committed outcomes
// in delivery order with a continuity cursor, reads pinned position-ordered
// snapshots, and retries failed/blocked positions without allocating new
// positions.
import { Run, RunView, type CallOptions, type Recording } from "@goodfetch/collie-client";
import type {
  Caller,
  RunFinishParams,
  RunStarted,
  RunStopParams,
} from "@goodfetch/collie-client/generated";
import {
  alsoInNamespace,
  ensureRunOpen,
  ensureRunViewOpen,
  limitList,
  timeoutOf,
  warnEntry,
  type ClientConnection,
  type RunHost,
  type Sequence,
} from "@goodfetch/collie-client/runtime";
import { crawlRunHost, type CrawlHost } from "./crawl-run.ts";
import type { FoxhoundLimits } from "./foxhound.ts";
import {
  foxhoundOperations,
  type BatchAppendParams,
  type BatchAppended,
  type BatchDeliverParams,
  type BatchDeliveriesPage,
  type BatchInput,
  type BatchInputReceipt,
  type BatchRetried,
  type BatchRetryParams,
  type BatchSnapshotPage,
  type BatchSnapshotParams,
  type BatchStartParams,
  type BatchStarted,
  type CrawlExtraction,
  type CrawlRunProgress,
  type CrawlRunReport,
  type DeliveryCursor,
  type FoxhoundOperationTypes,
  type InputPosition,
} from "./generated/index.ts";
import {
  settingsOnWire,
  warnDeprecatedSettings,
  type CrawlSettings,
} from "./generated/settings.ts";

/** What `Foxhound.startBatch` takes: Run identity, extraction, Limits, timeout, settings, recording, and detachment. */
export interface StartBatchOptions {
  /** Names the Run for good (ADR 0102). */
  readonly runId?: string | undefined;
  /** Checkpoint path on the engine's machine to resume from (requires `runId`). */
  readonly checkpoint?: string | undefined;
  /** Its tags: at most 16, each at most 64 characters (ADR 0036). */
  readonly tags?: readonly string[] | undefined;
  /** Code-free extraction settings (defaults to Markdown, no link following). */
  readonly extraction?: CrawlExtraction | undefined;
  /** Its own Limits (ADR 0080), Foxhound's Paid fetches included. */
  readonly limits?: FoxhoundLimits | undefined;
  /**
   * How long the Run may last, in milliseconds, overriding `timeout.run`
   * for this Run; `null` for no timeout (ADR 0080). A zero, negative or
   * non-integer value fails with `setting_invalid` before anything is sent.
   */
  readonly timeout?: number | null | undefined;
  /**
   * Its settings, Collie's and Foxhound's, nested by camelCase segment
   * (ADRs 0083 and 0093).
   */
  readonly settings?: CrawlSettings | undefined;
  /** The Response recording the batch replays or records (ADR 0105). */
  readonly recording?: Recording | undefined;
  /**
   * Whether an eligible autonomous batch outlives its program on a Daemon
   * (ADR 0102); any unsupported target fails with `detach_unsupported`.
   */
  readonly detached?: boolean | undefined;
  /** Cancels the wait for `batch.start` to answer. */
  readonly signal?: AbortSignal | undefined;
}

/** What `BatchRun.deliveries` and `BatchView.deliveries` take. */
export interface BatchDeliverOptions {
  /** Opaque delivery cursor returned by an earlier page or item. */
  readonly after?: DeliveryCursor | undefined;
  /** Maximum deliveries returned on this page. */
  readonly limit?: number | undefined;
  /** Maximum serialized bytes returned on this page. */
  readonly maxBytes?: number | undefined;
  /** Wait for the next committed delivery while the batch is live. */
  readonly wait?: boolean | undefined;
  /** Cancels the wait for `batch.deliver` to answer. */
  readonly signal?: AbortSignal | undefined;
}

/** What `BatchRun.snapshot` and `BatchView.snapshot` take. */
export interface BatchSnapshotOptions {
  /** Pinned delivery upper bound from page 1 of a snapshot. */
  readonly throughDelivery?: number | undefined;
  /** Continuity digest at `throughDelivery` from page 1. */
  readonly throughDigest?: string | undefined;
  /** Pinned visible position count from page 1 of a snapshot. */
  readonly throughPositions?: number | undefined;
  /** Return entries after this input position within the pinned snapshot. */
  readonly afterPosition?: InputPosition | undefined;
  /** Carries pinned bounds and `nextAfterPosition` forward from an earlier snapshot page. */
  readonly continueFrom?: BatchSnapshotPage | undefined;
  /** Maximum entries returned on this page. */
  readonly limit?: number | undefined;
  /** Maximum serialized bytes returned on this page. */
  readonly maxBytes?: number | undefined;
  /** Cancels the wait for `batch.snapshot` to answer. */
  readonly signal?: AbortSignal | undefined;
}

/** What `BatchRun.retry` takes. */
export interface BatchRetryOptions {
  /** Input positions to retry; omitted retries all failed requests. */
  readonly positions?: readonly InputPosition[] | undefined;
  /** When `true`, also retries requests whose latest outcome is `blocked`. */
  readonly blocked?: boolean | undefined;
  /** Run-layer settings when reopening an ended batch. */
  readonly settings?: CrawlSettings | undefined;
  /** Cancels the wait for `batch.retry` to answer. */
  readonly signal?: AbortSignal | undefined;
}

async function readBatchDeliveries(
  calls: Caller<FoxhoundOperationTypes>,
  runId: string,
  ensureOpen: (operation: string) => void,
  options: BatchDeliverOptions,
): Promise<BatchDeliveriesPage> {
  warnEntry(foxhoundOperations, "batch.deliver");
  options.signal?.throwIfAborted();
  ensureOpen("batch.deliver");
  const params: BatchDeliverParams = {
    runId,
    ...(options.after === undefined ? {} : { after: options.after }),
    ...(options.limit === undefined ? {} : { limit: options.limit }),
    ...(options.maxBytes === undefined ? {} : { maxBytes: options.maxBytes }),
    ...(options.wait === true ? { wait: true } : {}),
  };
  return calls.call(
    "batch.deliver",
    params,
    options.signal === undefined ? {} : { signal: options.signal },
  );
}

async function readBatchSnapshot(
  calls: Caller<FoxhoundOperationTypes>,
  runId: string,
  ensureOpen: (operation: string) => void,
  options: BatchSnapshotOptions,
): Promise<BatchSnapshotPage> {
  warnEntry(foxhoundOperations, "batch.snapshot");
  options.signal?.throwIfAborted();
  ensureOpen("batch.snapshot");
  const prev = options.continueFrom;
  const throughDelivery = options.throughDelivery ?? prev?.throughDelivery;
  const throughDigest = options.throughDigest ?? prev?.throughDigest ?? undefined;
  const throughPositions = options.throughPositions ?? prev?.totalPositions;
  const afterPosition = options.afterPosition ?? prev?.nextAfterPosition ?? undefined;
  const params: BatchSnapshotParams = {
    runId,
    ...(throughDelivery === undefined ? {} : { throughDelivery }),
    ...(throughDigest === undefined ? {} : { throughDigest }),
    ...(throughPositions === undefined ? {} : { throughPositions }),
    ...(afterPosition === undefined ? {} : { afterPosition }),
    ...(options.limit === undefined ? {} : { limit: options.limit }),
    ...(options.maxBytes === undefined ? {} : { maxBytes: options.maxBytes }),
  };
  return calls.call(
    "batch.snapshot",
    params,
    options.signal === undefined ? {} : { signal: options.signal },
  );
}

/** Sends `batch.start` on `connection` and returns a live `BatchRun` handle. */
export async function startBatchRun(
  connection: ClientConnection,
  crawlHost: CrawlHost,
  inputs: readonly BatchInput[],
  options: StartBatchOptions,
): Promise<BatchRun> {
  warnEntry(foxhoundOperations, "batch.start");
  options.signal?.throwIfAborted();
  const settings = settingsOnWire(options.settings);
  const limits = limitList(options.limits);
  const timeout = timeoutOf(options.timeout, "timeout.run");
  const detached = options.detached === true;
  const prepared = await connection.prepareRecording(options.recording);
  const recordPath = prepared.recording?.mode === "record" ? prepared.recording.path : undefined;
  const project = connection.project();
  const params: BatchStartParams = {
    inputs: [...inputs],
    ...(options.runId === undefined ? {} : { runId: options.runId }),
    ...(options.checkpoint === undefined ? {} : { checkpoint: options.checkpoint }),
    ...(options.tags === undefined ? {} : { tags: [...options.tags] }),
    ...(options.extraction === undefined ? {} : { extraction: options.extraction }),
    ...(limits.length === 0 ? {} : { limits }),
    ...(timeout === undefined ? {} : { timeout }),
    ...(settings === undefined ? {} : { settings }),
    ...(prepared.recording === undefined ? {} : { recording: prepared.recording }),
    ...(prepared.recordingBytes === undefined ? {} : { recordingBytes: prepared.recordingBytes }),
    ...(project === undefined ? {} : { project }),
    ...(detached ? { detached } : {}),
  };
  const { signal } = options;
  let batchStarted: BatchStarted | undefined;
  return connection.startRun(
    "batch.start",
    async () => {
      warnDeprecatedSettings(params.settings);
      const started = await crawlHost.calls.call(
        "batch.start",
        params,
        signal === undefined ? {} : { signal },
      );
      batchStarted = started;
      const runStarted: RunStarted = {
        runId: started.runId,
        startedAs: "new",
        lifecycle: "running",
        needs: "foxhound",
      };
      return runStarted;
    },
    (host, runStarted) => {
      if (batchStarted === undefined) {
        throw new TypeError("invariant: batch.start answered before building BatchRun");
      }
      return new BatchRun(host, runStarted, batchStarted, crawlHost, detached, recordPath);
    },
  );
}

/**
 * A live or ended indexed batch Run returned by `Foxhound.startBatch`
 * (ADR 0103, spec #4753, #4819, #4820).
 */
export class BatchRun extends Run {
  readonly #crawlHost: CrawlHost;
  readonly #started: BatchStarted;

  /** @internal `Foxhound.startBatch()` opens a batch Run; a program never constructs one. */
  constructor(
    host: RunHost,
    runStarted: RunStarted,
    started: BatchStarted,
    crawlHost: CrawlHost,
    detached = false,
    recordPath?: string,
  ) {
    super(crawlRunHost(host), runStarted, detached, recordPath);
    alsoInNamespace(this, "batch");
    this.#crawlHost = crawlHost;
    this.#started = started;
  }

  /** Writer epoch returned when the batch started or resumed. */
  runEpoch(): number {
    return this.#started.runEpoch;
  }

  /** Number of inputs assigned immutable positions at start. */
  acceptedPositions(): number {
    return this.#started.acceptedPositions;
  }

  /** Highest committed delivery sequence staged when the batch started. */
  initialUpperBound(): number {
    return this.#started.initialUpperBound;
  }

  /** Per-input admission receipts in ascending `InputPosition` order from `batch.start`. */
  positions(): readonly BatchInputReceipt[] {
    return [...this.#started.positions];
  }

  /**
   * Appends additional inputs to an open live batch Run while intake is open,
   * assigning contiguous immutable input positions without creating orphaned
   * positions on intake closure.
   *
   * @experimental
   */
  async append(inputs: readonly BatchInput[], options: CallOptions = {}): Promise<BatchAppended> {
    warnEntry(foxhoundOperations, "batch.append");
    options.signal?.throwIfAborted();
    ensureRunOpen(this, "batch.append");
    const params: BatchAppendParams = {
      runId: this.id(),
      inputs: [...inputs],
    };
    return this.#crawlHost.calls.call(
      "batch.append",
      params,
      options.signal === undefined ? {} : { signal: options.signal },
    );
  }

  /**
   * Reads committed batch deliveries in delivery order after an optional
   * cursor, bounded by count and byte limits.
   *
   * @experimental
   */
  deliveries(options: BatchDeliverOptions = {}): Promise<BatchDeliveriesPage> {
    return readBatchDeliveries(
      this.#crawlHost.calls,
      this.id(),
      (operation) => {
        ensureRunOpen(this, operation);
      },
      options,
    );
  }

  /**
   * Reads a bounded position-ordered snapshot of a batch Run pinned to page
   * 1's delivery upper bound.
   *
   * @experimental
   */
  snapshot(options: BatchSnapshotOptions = {}): Promise<BatchSnapshotPage> {
    return readBatchSnapshot(
      this.#crawlHost.calls,
      this.id(),
      (operation) => {
        ensureRunOpen(this, operation);
      },
      options,
    );
  }

  /**
   * Retries failed or blocked requests in a batch Run, updating existing
   * input positions without adding new ones.
   *
   * @experimental
   */
  async retry(options: BatchRetryOptions = {}): Promise<BatchRetried> {
    warnEntry(foxhoundOperations, "batch.retry");
    options.signal?.throwIfAborted();
    ensureRunOpen(this, "batch.retry");
    const settings = settingsOnWire(options.settings);
    const project = this.#crawlHost.connection.project();
    const params: BatchRetryParams = {
      runId: this.id(),
      ...(options.positions === undefined || options.positions.length === 0
        ? {}
        : { positions: [...options.positions] }),
      ...(options.blocked === true ? { blocked: true } : {}),
      ...(settings === undefined ? {} : { settings }),
      ...(project === undefined ? {} : { project }),
    };
    warnDeprecatedSettings(params.settings);
    return this.#crawlHost.calls.call(
      "batch.retry",
      params,
      options.signal === undefined ? {} : { signal: options.signal },
    );
  }

  /**
   * Lets a Run finish and answers its Run report: a Run its program drives ends
   * at once, `finished` and `complete`; a crawl ends once its work items are
   * done, and a keep-alive crawl (`crawl.keep_alive`), which waits for new work
   * while nothing is left, ends once this call lets it and its work items are
   * done. A Run something stopped first answers its report saying `stopped`. A
   * Run that ended `failed` fails the call with the error that failed it, and a
   * write at its end that failed, such as its Plan file's, with that write's
   * error. Cancelling the call, or its `timeout` passing, which fails it with
   * `deadline_exceeded`, ends only the wait.
   *
   * @experimental
   */
  override finish(
    options: {
      readonly timeout?: RunFinishParams["timeout"] | undefined;
      readonly signal?: AbortSignal | undefined;
    } = {},
  ): Promise<CrawlRunReport> {
    return super.finish(options);
  }

  /**
   * Stops a Run at its next safe point with a Checkpoint, `stopped` and
   * `incomplete` as an abort by its program, resumable by its Run ID, and
   * answers its Run report; an ended Run's report is answered as it is. By
   * default, waiting for the safe point is bounded by `timeout.close` and the
   * safe point then waits up to `timeout.close` for any running Effect bodies
   * to settle; an explicit `timeout` bounds the whole wait (or `null` for no
   * bound). Past the bound, the call fails with `deadline_exceeded` and the
   * Run still stops. A Run that ended `failed` fails the call as `run.finish`
   * does.
   *
   * @experimental
   */
  override stop(
    options: {
      readonly timeout?: RunStopParams["timeout"] | undefined;
      readonly signal?: AbortSignal | undefined;
    } = {},
  ): Promise<CrawlRunReport> {
    return super.stop(options);
  }

  /**
   * Reads a Run's report: at once for a Run that ended, and at its end for a
   * live one, which the read never ends. A Run another engine works is read
   * through that engine, and one no engine works from its committed state,
   * never taking its writer lock. A Run that has no live writer and has not
   * ended fails with `run_interrupted`, whose `fix` names a start with its Run
   * ID, and a Run ID the Run index does not list with `run_not_found`.
   *
   * @experimental
   */
  override report(
    options: { readonly signal?: AbortSignal | undefined } = {},
  ): Promise<CrawlRunReport> {
    return super.report(options);
  }

  /**
   * Reads a Run's progress: what it does and why it waits. Without `after`, it
   * answers at once; given `after`, the position of the value the reader last
   * read, it waits for a change and answers the latest value, so values in
   * between are coalesced. The value whose `last` is true ends the sequence:
   * the Run ended, and its `lifecycle` and `stop_reason` say how, or no engine
   * works it (`writer: none`) until a start with its Run ID resumes it. A Run
   * another engine works is read through that engine, the owner the Run index
   * names, and one no engine works from its committed state; a read never takes
   * the Run's writer lock. A Run ID the Run index does not list fails with
   * `run_not_found`.
   *
   * @experimental
   */
  override progress(
    options: { readonly signal?: AbortSignal | undefined } = {},
  ): Sequence<CrawlRunProgress> {
    return super.progress(options);
  }
}

/**
 * Read-only view of an indexed batch Run opened by `Foxhound.openBatch` with
 * no round trip and no writer lock (ADR 0103). Reads committed deliveries and
 * pinned snapshots without starting or resuming execution.
 */
export class BatchView extends RunView {
  readonly #crawlHost: CrawlHost;

  /** @internal `Foxhound.openBatch()` opens a view; a program never constructs one. */
  constructor(host: RunHost, id: string, crawlHost: CrawlHost) {
    super(crawlRunHost(host), id);
    this.#crawlHost = crawlHost;
  }

  /**
   * Reads committed batch deliveries in delivery order after an optional
   * cursor, bounded by count and byte limits.
   *
   * @experimental
   */
  deliveries(options: BatchDeliverOptions = {}): Promise<BatchDeliveriesPage> {
    return readBatchDeliveries(
      this.#crawlHost.calls,
      this.id(),
      (operation) => {
        ensureRunViewOpen(this, operation);
      },
      options,
    );
  }

  /**
   * Reads a bounded position-ordered snapshot of a batch Run pinned to page
   * 1's delivery upper bound.
   *
   * @experimental
   */
  snapshot(options: BatchSnapshotOptions = {}): Promise<BatchSnapshotPage> {
    return readBatchSnapshot(
      this.#crawlHost.calls,
      this.id(),
      (operation) => {
        ensureRunViewOpen(this, operation);
      },
      options,
    );
  }

  /**
   * Reads a Run's report: at once for a Run that ended, and at its end for a
   * live one, which the read never ends. A Run another engine works is read
   * through that engine, and one no engine works from its committed state,
   * never taking its writer lock. A Run that has no live writer and has not
   * ended fails with `run_interrupted`, whose `fix` names a start with its Run
   * ID, and a Run ID the Run index does not list with `run_not_found`.
   *
   * @experimental
   */
  override report(
    options: { readonly signal?: AbortSignal | undefined } = {},
  ): Promise<CrawlRunReport> {
    return super.report(options);
  }

  /**
   * Reads a Run's progress: what it does and why it waits. Without `after`, it
   * answers at once; given `after`, the position of the value the reader last
   * read, it waits for a change and answers the latest value, so values in
   * between are coalesced. The value whose `last` is true ends the sequence:
   * the Run ended, and its `lifecycle` and `stop_reason` say how, or no engine
   * works it (`writer: none`) until a start with its Run ID resumes it. A Run
   * another engine works is read through that engine, the owner the Run index
   * names, and one no engine works from its committed state; a read never takes
   * the Run's writer lock. A Run ID the Run index does not list fails with
   * `run_not_found`.
   *
   * @experimental
   */
  override progress(
    options: { readonly signal?: AbortSignal | undefined } = {},
  ): Sequence<CrawlRunProgress> {
    return super.progress(options);
  }
}

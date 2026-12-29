// A crawl's Run (ADRs 0093, 0102 and 0103): the Run `Foxhound.startCrawl`
// opens, focusing on Handle ownership and mutations (`seeds`, `addSeed`,
// `addSeeds`, `retryFailed`, `reportSoFar`, `finish`, `stop`, `report`,
// `progress`, `close`) while delegating reads/Exports to `crawl-reads` and
// active-attempt aborting to `attempt`.
import { ClosedError, Run, type CallOptions } from "@goodfetch/collie-client";
import {
  collieOperations,
  type RunFinishParams,
  type RunStarted,
  type RunStopParams,
} from "@goodfetch/collie-client/generated";
import {
  alsoInNamespace,
  ensureRunOpen,
  warnEntry,
  type RunHost,
  type Sequence,
} from "@goodfetch/collie-client/runtime";
import { ActiveAttempts } from "./attempt.ts";
import type { Crawl, Dataset, DatasetRecord, Label, PayloadThen, RequestOptions } from "./crawl.ts";
import {
  crawlRunHost,
  exportCrawlDataset,
  exportCrawlStatic,
  readCrawlFailedRequests,
  readCrawlOutcomes,
  readCrawlRecords,
  readCrawlRejectedRecords,
  type CrawlReadHost,
  type FailedRequestsOptions,
  type OutcomesOptions,
  type RecordsOptions,
  type RejectedRecordsOptions,
} from "./crawl-reads.ts";
import type { Export, ExportOptions, StaticExport, StaticExportOptions } from "./export.ts";
import {
  foxhoundOperations,
  type CrawlRequestOutcome,
  type CrawlRunProgress,
  type CrawlRunReport,
  type CrawlSettings,
  type CrawlStarted,
  type Enqueued,
  type RejectedRecord,
  type RunReportSoFar,
  type RunRetryFailedParams,
  type Seed,
} from "./generated/index.ts";
import { settingsOnWire } from "./generated/settings.ts";
import { addCrawlSeed, addCrawlSeeds } from "./seed-stream.ts";

/** What `retryFailed()` takes. */
export interface RetryFailedOptions {
  /** Also re-admits requests whose latest outcome is `blocked`; `false` by default. */
  readonly blocked?: boolean | undefined;
  /** Settings from the retry on, read when the retry returns an ended Run to `running`. */
  readonly settings?: CrawlSettings | undefined;
  /** Cancels the call with the signal's reason. */
  readonly signal?: AbortSignal | undefined;
}

/** Internal construction options for `CrawlRun` lifecycle ownership. */
interface CrawlRunOptions {
  /** Whether the Run outlives its program (ADR 0102). */
  readonly detached?: boolean | undefined;
  /** Optional path where a recorded Response recording is saved when the Run ends. */
  readonly recordPath?: string | undefined;
  /** Shared registry of live attempts aborted when `close()` runs. */
  readonly attempts?: ActiveAttempts | undefined;
  /** Called once when the Run closes so its Connection can forget it. */
  readonly onClose?: ((run: CrawlRun) => void) | undefined;
  /** Stops extra worker processes when the Run ends or closes; none for single-process crawls. */
  readonly stopWorkers?: (() => Promise<void>) | undefined;
}

/** A crawl's Run, opened by `Foxhound.startCrawl` (ADR 0102). */
export class CrawlRun extends Run {
  /** Its crawl, whose Labels its seed calls validate against; none for a code-free crawl. */
  readonly #crawl: Crawl | undefined;
  readonly #crawlHost: CrawlReadHost;
  /** Each seed's original answer from `crawl.start`, read with no round trip. */
  readonly #seeds: readonly Enqueued[];
  /** Live attempts aborted when the Run closes. */
  readonly #attempts: ActiveAttempts;
  /** Called once when `close()` runs so its Connection forgets this Run. */
  readonly #onClose: ((run: CrawlRun) => void) | undefined;
  /** Stops extra worker processes when the Run ends or closes; none for single-process crawls. */
  readonly #stopWorkers: (() => Promise<void>) | undefined;
  /** Whether `close()` was called: it stops the attempts and forgets the Run once. */
  #closed = false;

  /**
   * @internal `Foxhound.startCrawl` opens a crawl's Run; a program never
   * constructs one. A `detached` start's Run outlives its program.
   */
  constructor(
    host: RunHost,
    started: CrawlStarted | RunStarted,
    crawl: Crawl | undefined,
    crawlHost: CrawlReadHost,
    options: CrawlRunOptions = {},
  ) {
    // Its report and progress are a crawl's (ADR 0120).
    super(crawlRunHost(host), started, options.detached ?? false, options.recordPath);
    // A crawl's Run takes the `crawl` operations beside a Run's (ADR 0099).
    alsoInNamespace(this, "crawl");
    this.#crawl = crawl;
    this.#crawlHost = crawlHost;
    this.#seeds = "seeds" in started && started.seeds !== undefined ? [...started.seeds] : [];
    this.#attempts = options.attempts ?? new ActiveAttempts();
    this.#onClose = options.onClose;
    this.#stopWorkers = options.stopWorkers;
  }

  /**
   * Lists each seed's answer, in the order the crawl's start gave them, as the
   * Frontier answered it when the Run began: added, with its crawl request's ID
   * and its URL as parsed, or not added, with its reason (`duplicate`,
   * `domain_policy`, `unsupported_scheme`, `invalid_url` or a cap's name). A
   * relative seed is `invalid_url`, since nothing gives it a base. So a crawl
   * that does nothing says why. Read from the Run's committed state, so it
   * works on a Run no program holds.
   *
   * Answered from `crawl.start`'s reply with no round trip, including after a
   * resume (ADR 0102).
   *
   * @experimental
   */
  seeds(): readonly Enqueued[] {
    return [...this.#seeds];
  }

  /**
   * Adds one seed to a running crawl, `run.addSeed`, admitted and answered as
   * soon as the Run state accepts it (written with the next Run-state batch at
   * the default durability, or committed before answering at `full`), and
   * answers as an enqueue does: added, with its crawl request's ID and its URL
   * as parsed, or not added, with its reason (`duplicate`,
   * `unsupported_scheme`, `invalid_url` or a cap's name). A relative seed is
   * `invalid_url`. An idle `crawl.keep_alive` crawl takes it and goes on.
   * Through a handler's context, naming its `attempt`, it is staged with that
   * attempt: once the attempt ended it fails with `attempt_ended`. A Run this
   * engine does not run as a live crawl, or a crawl already ending its Run,
   * fails with `run_not_found`.
   *
   * @experimental
   */
  addSeed(seed: Seed, options?: CallOptions): Promise<Enqueued>;
  addSeed<P extends object | undefined>(
    url: string,
    label: Label<P>,
    ...rest: PayloadThen<NoInfer<P>, RequestOptions & CallOptions>
  ): Promise<Enqueued>;
  async addSeed(
    seedOrUrl: Seed | string,
    labelOrOptions?: Label<object | undefined> | CallOptions,
    ...rest: unknown[]
  ): Promise<Enqueued> {
    return addCrawlSeed({
      calls: this.#crawlHost.calls,
      runId: this.id(),
      crawl: this.#crawl,
      ensureOpen: (operation) => {
        ensureRunOpen(this, operation);
      },
      seedOrUrl,
      labelOrOptions,
      rest,
      attempt: undefined,
    });
  }

  /**
   * Takes a stream of seeds for a running crawl, `run.addSeeds`, and answers
   * each as `run.add_seed` does, in order, so a million seeds never sit in
   * memory. The engine grants the call 256 credits with `$/credit`, one seed
   * each; the Client sends seeds in `$/seeds {id, seeds, end?}` batches, never
   * more than its credits, and the engine admits each batch (staged with
   * `attempt` when named, or written with the next Run-state batch at default
   * durability), sends its answers in one `$/enqueued {id, answers}` and
   * grants as many credits again. Once it answered the batch marked `end`, the
   * call answers how many seeds were added and how many were not. Cancelling
   * it keeps the seeds already answered. A batch beyond the credits granted,
   * or a seed that is no seed, fails the call with `invalid_params`; a Run
   * this engine does not run as a live crawl, or a crawl already ending its
   * Run, fails with `run_not_found`.
   *
   * @experimental
   */
  addSeeds(
    source: Iterable<Seed> | AsyncIterable<Seed>,
    options: CallOptions = {},
  ): Sequence<Enqueued> {
    return addCrawlSeeds({
      connection: this.#crawlHost.connection,
      runId: this.id(),
      crawl: this.#crawl,
      ensureOpen: (operation) => {
        ensureRunOpen(this, operation);
      },
      source,
      options,
      attempt: undefined,
    });
  }

  /**
   * Streams committed Records of a Dataset in number order from the start or
   * after `after` via `$/record` paced by `$/credit`. Follows a live Run
   * unless bounded by `through`, supports `wall` and `fresh` reads, never
   * slows the crawl, and fails with `dataset_unknown` or `dataset_gap`.
   *
   * Reads `dataset`'s Records (ADR 0103), each as the engine streams it,
   * and the iteration ends once the engine answers. Each Record's value is
   * the Dataset's own type, parsed by its typed schema with each top-level
   * field the schema does not know kept; a Record the schema refuses ends
   * the iteration with `record_invalid` naming its `number`, past which
   * `after` resumes. Its stream is sent
   * when it is called (ADR 0081), and `break`,
   * `return()`, `close()`, `using` or releasing it unread cancel it at
   * once; after a remote Daemon's dropped link, it is sent again after
   * the last Record read (spec 606). On a closed Run it throws `closed`,
   * sending nothing.
   *
   * @experimental
   */
  records<I extends object, O>(
    dataset: Dataset<I, O>,
    options: RecordsOptions = {},
  ): Sequence<DatasetRecord<O>> {
    return readCrawlRecords(
      this.#crawlHost,
      this.id(),
      (operation) => {
        ensureRunOpen(this, operation);
      },
      dataset,
      options,
      "follows",
    );
  }

  /**
   * Reads a crawl Dataset's rejected Records in commit order from the start
   * or after `after`, with rejection reason, paths, Hook, and request
   * metadata. Follows a live Run unless bounded by `through`, never slows
   * the Run, and fails with `dataset_unknown`.
   *
   * Reads `dataset`'s rejected Records (ADRs 0103, 0104) page after page,
   * each Record's JSON as it was pushed, never parsed, and the iteration
   * ends once a page says the table is read to its end. Its first page is
   * asked when it is called (ADR 0081), each next one once the program has
   * read on, and `break`, `return()`, `close()`, `using` or releasing it
   * unread cancel the read at once. On a closed Run it throws `closed`,
   * sending nothing.
   *
   * @experimental
   */
  rejectedRecords<I extends object, O>(
    dataset: Dataset<I, O>,
    options: RejectedRecordsOptions = {},
  ): Sequence<RejectedRecord> {
    return readCrawlRejectedRecords(
      this.#crawlHost,
      this.id(),
      (operation) => {
        ensureRunOpen(this, operation);
      },
      dataset,
      options,
      "follows",
    );
  }

  /**
   * Writes a Dataset Export of committed Records in number order to the
   * Run's folder (`export.save_as` / `export.stream` read it). Supports
   * table, JSON/XML/feed, and typed formats, `gzip`/`zstd` compression, and
   * `wall` filtering. Fails with `dataset_unknown`, `setting_invalid`,
   * `file_write_failed`, `sheet_capacity_exceeded`,
   * `export_selection_changed`, or `csv_header_collision`.
   *
   * @experimental
   */
  async export<I extends object, O>(
    dataset: Dataset<I, O>,
    options: ExportOptions,
  ): Promise<Export> {
    return exportCrawlDataset(
      this.#crawlHost,
      this.id(),
      (operation) => {
        ensureRunOpen(this, operation);
      },
      dataset,
      options,
    );
  }

  /**
   * Export a crawl Run's captures to a sanitized offline static HTML folder
   * with hashes and missing report.
   *
   * @experimental
   */
  async exportStatic(options: StaticExportOptions = {}): Promise<StaticExport> {
    return exportCrawlStatic(
      this.#crawlHost,
      this.id(),
      (operation) => {
        ensureRunOpen(this, operation);
      },
      options,
    );
  }

  /**
   * A log of endings, not current state: a re-admitted request's new outcome
   * supersedes the old by `request.id` (ADRs 0102, 0117).
   *
   * Reads a crawl's outcomes from its committed state, in commit order: from
   * the first, after a position, or with `after: "now"` from the next commit.
   * Its filters, `kinds`, `labels` and `codes` (an Error code any of the
   * request's failed attempts failed with), run in the engine. While the Run
   * is live and nothing new matches, it waits for the next commit; a page says
   * `ended` once the Run has ended, or has no live writer, and nothing more
   * matches. A reader never slows the Run. A request `run.retry_failed`
   * re-admits ends again, and its later outcome supersedes the earlier one by
   * `request.id`.
   *
   * @experimental
   */
  outcomes(options: OutcomesOptions = {}): Sequence<CrawlRequestOutcome> {
    return readCrawlOutcomes(
      this.#crawlHost,
      this.id(),
      (operation) => {
        ensureRunOpen(this, operation);
      },
      options,
    );
  }

  /**
   * Reads from a crawl's committed state the requests whose latest outcome is
   * `failed`, and with `blocked` also `blocked`, each with that outcome:
   * exactly those `run.retry_failed` re-admits with the same option. A skip is
   * a decision and is never listed.
   *
   * @experimental
   */
  async failedRequests(
    options: FailedRequestsOptions = {},
  ): Promise<readonly CrawlRequestOutcome[]> {
    return readCrawlFailedRequests(
      this.#crawlHost,
      this.id(),
      (operation) => {
        ensureRunOpen(this, operation);
      },
      options,
    );
  }

  /**
   * Re-admits every crawl request whose latest outcome is `failed` (and
   * `blocked` when `blocked: true`) in the same Run, preserving ID, Label,
   * Payload, and depth with fresh retries; skips are never re-admitted.
   * Reopens an ended Run under `settings`. Fails with `run_interrupted` or
   * `label_unknown`.
   *
   * @experimental
   */
  async retryFailed(options: RetryFailedOptions = {}): Promise<number> {
    warnEntry(foxhoundOperations, "run.retry_failed");
    ensureRunOpen(this, "run.retry_failed");
    const settings = settingsOnWire(options.settings);
    const project = this.#crawlHost.connection.project();
    const params: RunRetryFailedParams = {
      runId: this.id(),
      blocked: options.blocked === true,
      ...(settings === undefined ? {} : { settings }),
      ...(project === undefined ? {} : { project }),
    };
    const result = await this.#crawlHost.calls.call("run.retry_failed", params, {
      signal: options.signal,
    });
    return result.readmitted;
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
   * The report is a crawl's (ADR 0120): a Run's report with its request
   * totals, its Records per Dataset, its Sinks, its sitemaps and the rules it
   * learned. Its Completeness is `incomplete` or `unverified` when a setting
   * cut the crawl short, its reason naming the setting and the count it
   * refused.
   *
   * @experimental
   */
  override async finish(
    options: {
      readonly timeout?: RunFinishParams["timeout"] | undefined;
      readonly signal?: AbortSignal | undefined;
    } = {},
  ): Promise<CrawlRunReport> {
    // A crawl's Run reads `run.finish`'s answer as a crawl's report (`crawlRunHost`).
    const report = await super.finish(options);
    await this.#stopWorkers?.();
    return report;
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
   * The report is a crawl's: no attempt in flight commits, and its work items
   * return to pending.
   *
   * @experimental
   */
  override async stop(
    options: {
      readonly timeout?: RunStopParams["timeout"] | undefined;
      readonly signal?: AbortSignal | undefined;
    } = {},
  ): Promise<CrawlRunReport> {
    // A crawl's Run reads `run.stop`'s answer as a crawl's report (`crawlRunHost`).
    const report = await super.stop(options);
    await this.#stopWorkers?.();
    return report;
  }

  /**
   * Reads a Run's report: at once for a Run that ended, and at its end for a
   * live one, which the read never ends. A Run another engine works is read
   * through that engine, and one no engine works from its committed state,
   * never taking its writer lock. A Run that has no live writer and has not
   * ended fails with `run_interrupted`, whose `fix` names a start with its Run
   * ID, and a Run ID the Run index does not list with `run_not_found`.
   *
   * The report is a crawl's.
   *
   * @experimental
   */
  override report(
    options: { readonly signal?: AbortSignal | undefined } = {},
  ): Promise<CrawlRunReport> {
    // A crawl's Run reads `run.report`'s answer as a crawl's report (`crawlRunHost`).
    return super.report(options);
  }

  /**
   * Reads a Continuous crawl's report while it runs: its Lifecycle, Usage,
   * Learned rules, Sinks, warnings and Freshness, built from the same parts
   * as the Run report, with no Verdict and no Completeness. A Run another
   * engine works is read through that engine, and one no engine works from
   * its committed state, never taking its writer lock. On a Run that is not
   * a Continuous crawl, fails with `run_not_continuous`; on a Run ID the Run
   * index does not list, fails with `run_not_found`.
   *
   * @experimental
   */
  async reportSoFar(
    options: { readonly signal?: AbortSignal | undefined } = {},
  ): Promise<RunReportSoFar> {
    warnEntry(foxhoundOperations, "run.report_so_far");
    ensureRunOpen(this, "run.report_so_far");
    return await this.#crawlHost.calls.call(
      "run.report_so_far",
      { runId: this.id() },
      { signal: options.signal },
    );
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
   * Each value is a crawl's (ADR 0120): a Run's progress with its requests by
   * state, its concurrency, the requests in flight, the domains it waits on and
   * whether it waits idle, read with `for await` as a Run's progress is.
   *
   * @experimental
   */
  override progress(
    options: { readonly signal?: AbortSignal | undefined } = {},
  ): Sequence<CrawlRunProgress> {
    // A crawl's Run reads `run.progress`'s answers as a crawl's progress (`crawlRunHost`).
    return super.progress(options);
  }

  /**
   * Leaving the scope or `close()` stops the Run with a Checkpoint.
   * `finish()` ends it.
   *
   * Closes the Run; idempotent. Every attempt still running is stopped
   * first: its context's calls fail with `closed` and the handler's page
   * answers no more. A Run still running is then stopped as `close()`
   * stops any Run.
   *
   * Stops a Run at its next safe point, `stopped` and `incomplete`: no
   * attempt in flight commits, and its work items return to pending.
   * Answers its Run report; an ended Run's report is answered as it is. A
   * Run whose engine died is stopped by this engine, which takes its writer
   * role at the next run epoch; a Run another engine writes is stopped by
   * that engine, the owner the Run index names.
   *
   * @experimental
   */
  override async close(): Promise<void> {
    warnEntry(collieOperations, "run.abort");
    if (this.#closed) {
      await super.close();
      await this.#stopWorkers?.();
      return;
    }
    this.#closed = true;
    this.#attempts.abortAll(
      new ClosedError(`the Run ${this.id()} is closed, which stopped the handler's attempt`, {
        fix: "Keep the Run open until its crawl is done, or start it again by its Run ID.",
      }),
    );
    this.#onClose?.(this);
    try {
      await super.close();
    } finally {
      await this.#stopWorkers?.();
    }
  }
}

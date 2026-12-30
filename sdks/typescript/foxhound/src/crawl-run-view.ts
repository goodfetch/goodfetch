// A read-only view of a crawl's Run another program started (ADRs 0102 and
// 0103; issue 1489), opened by `Foxhound.openCrawlRun()` with no round trip
// and no writer lock. Reads its progress, report, trace, Key-value store,
// outcomes, failed requests, Records, rejected Records and Exports, typed by
// the program's own `Dataset` handles. Closing it frees only the view: the
// Run goes on.
import { RunView } from "@goodfetch/collie-client";
import { ensureRunViewOpen, type RunHost, type Sequence } from "@goodfetch/collie-client/runtime";
import type { Dataset, DatasetRecord } from "./crawl.ts";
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
import type {
  CrawlRequestOutcome,
  CrawlRunProgress,
  CrawlRunReport,
  RejectedRecord,
} from "./generated/index.ts";

/**
 * A read-only view of a crawl's Run named by its Run ID, opened by
 * `Foxhound.openCrawlRun()` with no round trip (ADRs 0102 and 0103). It takes
 * no writer lock and never resumes the Run; closing it frees only the view.
 *
 * On a Run with no live writer, its sequences end after what is committed and
 * `report()` raises `run_interrupted` whose `fix` names a start with the Run's
 * ID.
 */
export class CrawlRunView extends RunView {
  readonly #crawlHost: CrawlReadHost;
  readonly #actingForModel: boolean;

  /** @internal `Foxhound.openCrawlRun()` opens a view; a program never constructs one. */
  constructor(host: RunHost, id: string, crawlHost: CrawlReadHost, actingForModel = false) {
    super(crawlRunHost(host), id);
    this.#crawlHost = crawlHost;
    this.#actingForModel = actingForModel;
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
   * Each value is a crawl's (ADR 0120).
   *
   * @experimental
   */
  override progress(
    options: { readonly signal?: AbortSignal | undefined } = {},
  ): Sequence<CrawlRunProgress> {
    return super.progress(options);
  }

  /**
   * Streams committed Records of a Dataset in number order from the start or
   * after `after` via `$/record` paced by `$/credit`. Follows a live Run
   * unless bounded by `through`, supports `wall` and `fresh` reads, never
   * slows the crawl, and fails with `dataset_unknown` or `dataset_gap`.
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
        ensureRunViewOpen(this, operation);
      },
      dataset,
      options,
      "follows",
      this.#actingForModel,
    );
  }

  /**
   * Reads a crawl Dataset's rejected Records in commit order from the start
   * or after `after`, with rejection reason, paths, Hook, and request
   * metadata. Follows a live Run unless bounded by `through`, never slows
   * the Run, and fails with `dataset_unknown`.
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
        ensureRunViewOpen(this, operation);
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
  export<I extends object, O>(dataset: Dataset<I, O>, options: ExportOptions): Promise<Export> {
    return exportCrawlDataset(
      this.#crawlHost,
      this.id(),
      (operation) => {
        ensureRunViewOpen(this, operation);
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
  exportStatic(options: StaticExportOptions = {}): Promise<StaticExport> {
    return exportCrawlStatic(
      this.#crawlHost,
      this.id(),
      (operation) => {
        ensureRunViewOpen(this, operation);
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
        ensureRunViewOpen(this, operation);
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
  failedRequests(options: FailedRequestsOptions = {}): Promise<readonly CrawlRequestOutcome[]> {
    return readCrawlFailedRequests(
      this.#crawlHost,
      this.id(),
      (operation) => {
        ensureRunViewOpen(this, operation);
      },
      options,
    );
  }
}

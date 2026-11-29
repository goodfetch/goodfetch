// `FoxhoundDatasetLoader` for `@goodfetch/foxhound-langchain`
// (ADRs 0070 and 0095; spec #611, issue 1523): a lazy LangChain document
// loader (not a retriever) that reads a crawl's Records through
// `openCrawlRun` with no writer lock.
import { Dataset, type CrawlRunView, type DatasetRecord } from "@goodfetch/foxhound";
import { BaseDocumentLoader } from "@langchain/core/document_loaders/base";
import { Document } from "@langchain/core/documents";
import type { ReadonlyJsonValue } from "../../../collie/shared/index.ts";

/** Minimal Foxhound client surface needed by {@link FoxhoundDatasetLoader}. */
export interface FoxhoundLoaderClient {
  openCrawlRun(runId: string): Promise<CrawlRunView>;
  call?(
    operation: string,
    params?: Readonly<Record<string, ReadonlyJsonValue>>,
    options?: { readonly signal?: AbortSignal | undefined },
  ): Promise<ReadonlyJsonValue>;
}

/** Options for {@link FoxhoundDatasetLoader}. */
export interface FoxhoundDatasetLoaderOptions {
  /** Foxhound client used to open a read-only `CrawlRunView` (no writer lock). */
  readonly foxhound: FoxhoundLoaderClient;
  /** The crawl Run's ID. */
  readonly runId: string;
  /** The Dataset's name (for example `"catalog"` or `"pages"`). */
  readonly dataset: string;
  /**
   * Field in each Record's `value` to place in `Document.pageContent`.
   * When omitted, uses `"markdown"` or `"text"` if present as a string, else
   * the JSON serialization of `record.value`.
   */
  readonly contentField?: string | undefined;
  /** Additional top-level fields from `record.value` to copy into `Document.metadata`. */
  readonly metadataFields?: readonly string[] | undefined;
  /** Start reading strictly after this Record number; absent starts at the first Record. */
  readonly after?: number | undefined;
  /**
   * When `false` (default), yields only Records already committed when reading
   * starts. When `true`, follows a live Run and yields newly committed Records
   * until the Run ends.
   */
  readonly follow?: boolean | undefined;
  /** Optional AbortSignal to cancel lazy iteration. */
  readonly signal?: AbortSignal | undefined;
}

function isPlainRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function extractContent(value: unknown, contentField: string | undefined): string {
  if (contentField !== undefined) {
    if (!isPlainRecord(value)) {
      return "";
    }
    const field = value[contentField];
    if (field === undefined || field === null) {
      return "";
    }
    return typeof field === "string" ? field : JSON.stringify(field);
  }
  if (typeof value === "string") {
    return value;
  }
  if (isPlainRecord(value)) {
    if (typeof value["markdown"] === "string") {
      return value["markdown"];
    }
    if (typeof value["text"] === "string") {
      return value["text"];
    }
  }
  return JSON.stringify(value);
}

function recordToDocument(
  runId: string,
  datasetName: string,
  record: DatasetRecord<unknown>,
  contentField: string | undefined,
  metadataFields: readonly string[] | undefined,
): Document {
  const metadata: Record<string, unknown> = {};
  if (metadataFields && isPlainRecord(record.value)) {
    for (const field of metadataFields) {
      if (Object.hasOwn(record.value, field)) {
        metadata[field] = record.value[field];
      }
    }
  }
  metadata["run_id"] = runId;
  metadata["dataset"] = datasetName;
  metadata["number"] = record.number;
  metadata["url"] = record.url;
  metadata["request_id"] = record.requestId;
  metadata["committed_at"] =
    record.committedAt instanceof Date
      ? record.committedAt.toISOString()
      : String(record.committedAt);
  return new Document({
    pageContent: extractContent(record.value, contentField),
    metadata,
  });
}

async function readCommittedCeiling(
  foxhound: FoxhoundLoaderClient,
  runId: string,
  datasetName: string,
  signal: AbortSignal | undefined,
): Promise<number | undefined> {
  if (typeof foxhound.call !== "function") {
    return undefined;
  }
  const page = await foxhound.call(
    "dataset.page",
    { run_id: runId, dataset: datasetName, columns: [], limit: 1 },
    { signal },
  );
  if (isPlainRecord(page) && typeof page["through"] === "number") {
    return page["through"];
  }
  return undefined;
}

/**
 * Lazily loads committed Records from a Foxhound crawl's Dataset as LangChain
 * `Document` objects through `openCrawlRun` without taking a writer lock.
 */
export class FoxhoundDatasetLoader extends BaseDocumentLoader {
  readonly #options: FoxhoundDatasetLoaderOptions;

  constructor(options: FoxhoundDatasetLoaderOptions) {
    super();
    this.#options = options;
  }

  /** Lazily yields one LangChain `Document` per committed Record. */
  async *lazyLoad(): AsyncGenerator<Document, void, void> {
    const { foxhound, runId, dataset, contentField, metadataFields, after, signal } = this.#options;
    const follow = this.#options.follow ?? false;

    const through = follow
      ? undefined
      : await readCommittedCeiling(foxhound, runId, dataset, signal);
    if (through !== undefined && (through === 0 || (after !== undefined && after >= through))) {
      return;
    }

    const view = await foxhound.openCrawlRun(runId);
    try {
      const ds = new Dataset<Record<string, unknown>, unknown>(dataset, undefined);
      for await (const record of view.records(ds, { after, through, signal })) {
        if (through !== undefined && record.number > through) {
          break;
        }
        yield recordToDocument(runId, dataset, record, contentField, metadataFields);
        if (through !== undefined && record.number >= through) {
          break;
        }
      }
    } finally {
      await view.close();
    }
  }

  /** Loads all matching Records into an array of LangChain `Document` objects. */
  override async load(): Promise<Document[]> {
    const docs: Document[] = [];
    for await (const doc of this.lazyLoad()) {
      docs.push(doc);
    }
    return docs;
  }
}

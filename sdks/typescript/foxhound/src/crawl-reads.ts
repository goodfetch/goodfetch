// Shared crawl-Run read and Export helpers (ADRs 0102, 0103, 0117 and 0120):
// owns the read-only crawl host interface, `crawlRunHost` projection for
// `CrawlRunReport` and `CrawlRunProgress`, shared read option types, credit
// constants, stream-framing helpers, and all six read/Export operations shared
// by `CrawlRun`, `CrawlRunView`, `BatchRun`/`BatchView`, and `AttemptRun`.
import type { Caller, CollieOperationTypes } from "@goodfetch/collie-client/generated";
import {
  collieWire,
  FOLLOWED_VALUE,
  fromWire,
  paged,
  resumable,
  Sequence,
  warnEntry,
  type ClientConnection,
  type CollieWireType,
  type RunHost,
  type SequenceOptions,
  type Stream,
  type WireField,
  type WirePath,
} from "@goodfetch/collie-client/runtime";
import { readRecord, type Dataset, type DatasetRecord, type Label } from "./crawl.ts";
import {
  makeExport,
  makeStaticExport,
  type Export,
  type ExportOptions,
  type StaticExport,
  type StaticExportOptions,
} from "./export.ts";
import {
  foxhoundOperations,
  type CrawlRequestOutcome,
  type CrawlRequestOutcomes,
  type DatasetRecord as WireDatasetRecord,
  type FoxhoundOperationTypes,
  type OutcomeKind,
  type OutcomesAfter,
  type RejectedRecord,
  type RejectedRecords,
  type RunExportParams,
  type RunExportStaticParams,
  type RunOutcomesParams,
} from "./generated/index.ts";
import { settingsOnWire } from "./generated/settings.ts";
import { foxhoundWire, type FoxhoundWireType } from "./generated/wire.ts";

/** How many Records `records()` lets the engine send before the program has read any. */
const RECORD_CREDITS = 64;
/** How many Records `records()` reads before it grants as many credits again. */
const RECORD_REGRANT = 32;
/**
 * How many rejected Records `rejectedRecords()` may have read before the
 * program has read any: no further page is asked once they are used, though
 * one page, of up to the engine's page size, may hand more.
 */
const REJECTED_CREDITS = 64;
/** How many rejected Records `rejectedRecords()` reads before it grants as many credits again. */
const REJECTED_REGRANT = 32;

/** Read-only crawl host shared by `CrawlRun`, `CrawlRunView`, `BatchRun`, `BatchView`, and `AttemptRunner`. */
export interface CrawlReadHost {
  /** The Connection. */
  readonly connection: ClientConnection;
  /** Foxhound's calls on it. */
  readonly calls: Caller<FoxhoundOperationTypes>;
}

/** What `records()` takes. */
export interface RecordsOptions {
  /** The number of the last Record a reader handled, read past; absent, from the first. */
  readonly after?: number | undefined;
  /** The number of the last Record to read; absent, follows a live Run until it ends. */
  readonly through?: number | undefined;
  /** `true` reads only Records whose page was read past a Wall, `false` only the others; absent, every Record. */
  readonly wall?: boolean | undefined;
  /** `true` starts a fresh read of currently retained Records (cannot combine with `after`). */
  readonly fresh?: boolean | undefined;
  /** Stops reading: the stream is cancelled and the iteration fails with the signal's reason. */
  readonly signal?: AbortSignal | undefined;
}

/** What `rejectedRecords()` takes. */
export interface RejectedRecordsOptions {
  /** The number of the last entry a reader handled, read past; absent, from the first. */
  readonly after?: number | undefined;
  /** Stops reading: the reads are cancelled and the iteration fails with the signal's reason. */
  readonly signal?: AbortSignal | undefined;
}

/** What `outcomes()` takes. */
export interface OutcomesOptions {
  /** Only outcomes of these kinds; absent, every kind. */
  readonly kinds?: readonly OutcomeKind[] | undefined;
  /** Only outcomes of requests of these Labels (names or Label handles); absent, every Label. */
  readonly labels?: readonly (string | Label<object | undefined>)[] | undefined;
  /** Only outcomes of requests one of whose failed attempts failed with one of these Error codes. */
  readonly codes?: readonly string[] | undefined;
  /** Where to start: after this commit position, or `"now"` for the next commit on; absent, from the first. */
  readonly after?: OutcomesAfter | undefined;
  /** Stops reading: the reads are cancelled and the iteration fails with the signal's reason. */
  readonly signal?: AbortSignal | undefined;
}

/** What `failedRequests()` takes. */
export interface FailedRequestsOptions {
  /** Also lists requests whose latest outcome is `blocked`; `false` by default. */
  readonly blocked?: boolean | undefined;
  /** Cancels the call with the signal's reason. */
  readonly signal?: AbortSignal | undefined;
}

/**
 * How far a read of a Run's Records goes: `follows` follows a live Run to
 * its end, as the program's own Run reads; `committed` reads through what
 * has committed when it is sent, then ends, as a handler's `ctx.run` reads,
 * whose Run cannot end while the handler holds its request (ADR 0103).
 */
type Reach = "follows" | "committed";

/** What a sequence's stream is opened with. */
type Opened = Parameters<SequenceOptions<unknown>["open"]>[0];

/**
 * The Run operations whose answers a crawl's Run reads as Foxhound's own
 * types (ADR 0120), each with the fields only Foxhound's type has beside
 * the Collie type the Connection reads it as first.
 */
const CRAWL_ANSWERS: Readonly<Partial<Record<keyof CollieOperationTypes, WirePath>>> = {
  "run.finish": crawlOwnFields("CrawlRunReport", "RunReport"),
  "run.stop": crawlOwnFields("CrawlRunReport", "RunReport"),
  "run.report": crawlOwnFields("CrawlRunReport", "RunReport"),
  "run.progress": crawlOwnFields("CrawlRunProgress", "RunProgress"),
};

/** Both Products' wire types, which a crawl's fields reach. */
const CRAWL_TYPES = { ...collieWire.types, ...foxhoundWire.types };

/**
 * `host` with the answers of `CRAWL_ANSWERS` read as a crawl's: the
 * Connection reads a Run's report and progress as Collie's, which keeps
 * the fields only a crawl's carry as sent, so these are read again as
 * Foxhound's types.
 */
export function crawlRunHost(host: RunHost): RunHost {
  const calls = host.calls;
  const crawlCalls: Caller<CollieOperationTypes> = {
    call: async (operation, params, options) => {
      const answer = await calls.call(operation, params, options);
      const own = CRAWL_ANSWERS[operation];
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- the answer keeps the operation's Collie type, which TypeScript cannot see `fromWire` keep: engine answers are not validated beyond `hello`'s protocol version (STYLE.md), and a crawl's report and progress are Collie's with Foxhound's fields read beside them.
      return (own === undefined ? answer : fromWire(answer, own, CRAWL_TYPES)) as typeof answer;
    },
  };
  return { ...host, calls: crawlCalls };
}

/** The fields only Foxhound's `type` has beside Collie's `base`. */
function crawlOwnFields(type: FoxhoundWireType, base: CollieWireType): WirePath {
  const known = fieldsOf(collieWire.types[base]);
  const own = Object.entries(fieldsOf(foxhoundWire.types[type])).filter(
    ([key]) => !Object.hasOwn(known, key),
  );
  return { fields: Object.fromEntries(own) };
}

/** The fields `path` names, none when it names no object. */
function fieldsOf(path: WirePath): Readonly<Record<string, WireField>> {
  return typeof path === "object" && "fields" in path ? path.fields : {};
}

/**
 * A stream that asks `bound` first, then sends the one `open` opens
 * through it, the credits granted meanwhile handed on. A failed `bound`
 * fails the stream.
 */
function sentAfter(bound: () => Promise<number>, open: (through: number) => Stream): Stream {
  let stream: Stream | undefined;
  let granted = 0;
  const result = bound().then((through) => {
    stream = open(through);
    if (granted > 0) stream.grant(granted);
    return stream.result;
  });
  return {
    result,
    grant: (credits) => {
      if (stream === undefined) granted += credits;
      else stream.grant(credits);
    },
  };
}

/** The number of the Record a `$/record` carries, read from its wire form alone. */
function recordNumberOf(params: unknown): number | undefined {
  if (typeof params !== "object" || params === null || !("record" in params)) return undefined;
  const { record } = params;
  if (typeof record !== "object" || record === null || !("number" in record)) return undefined;
  return typeof record.number === "number" ? record.number : undefined;
}

/** The Record a `$/record` notification carries; none for any other notification. */
function recordOf(method: string, params: unknown): WireDatasetRecord | undefined {
  if (method !== "$/record" || typeof params !== "object" || params === null) return undefined;
  if (!("record" in params)) return undefined;
  const record = fromWire(
    params.record,
    { type: "DatasetRecord" satisfies FoxhoundWireType },
    foxhoundWire.types,
  );
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- engine messages are not validated beyond `hello`'s protocol version (STYLE.md): a `$/record` carries a Dataset's Record, its declared fields in camelCase and its points in time read as `Date`s.
  return record as WireDatasetRecord;
}

/** @internal Shared `run.records` reader for `CrawlRun`, `CrawlRunView`, and `AttemptRun`. */
export function readCrawlRecords<I extends object, O>(
  crawlHost: CrawlReadHost,
  runId: string,
  ensureOpen: (operation: string) => void,
  dataset: Dataset<I, O>,
  options: RecordsOptions,
  reach: Reach,
  actingForModel = false,
): Sequence<DatasetRecord<O>> {
  warnEntry(foxhoundOperations, "run.records");
  ensureOpen("run.records");
  const connection = crawlHost.connection;
  const calls = crawlHost.calls;
  const params: {
    run_id: string;
    dataset: string;
    after?: number;
    through?: number;
    wall?: boolean;
    fresh?: boolean;
  } = {
    run_id: runId,
    dataset: dataset.name,
    ...(options.after === undefined ? {} : { after: options.after }),
    ...(options.through === undefined ? {} : { through: options.through }),
    ...(options.wall === undefined ? {} : { wall: options.wall }),
    ...(options.fresh ? { fresh: true } : {}),
  };
  const send = (opened: Opened, sending: typeof params): Stream =>
    resumable<number>(
      (sent) =>
        actingForModel
          ? connection.openModelStream("run.records", sending, sent)
          : connection.stream("run.records", sending, sent),
      opened,
      {
        read: (method, notification) => {
          const number = method === "$/record" ? recordNumberOf(notification) : undefined;
          return number === undefined ? undefined : { count: 1, last: number };
        },
        params: (last) => {
          if (last === undefined) {
            return sending;
          }
          const { fresh: _fresh, ...continuing } = sending;
          return { ...continuing, after: last };
        },
      },
    );
  return new Sequence({
    open: (opened) =>
      reach === "follows"
        ? send(opened, params)
        : sentAfter(
            async () => {
              const page = await calls.call(
                "dataset.page",
                { runId, dataset: dataset.name, columns: [], limit: 1 },
                { signal: opened.signal },
              );
              return options.through === undefined
                ? page.through
                : Math.min(options.through, page.through);
            },
            (through) => send(opened, { ...params, through }),
          ),
    itemOf: (method, notification) => {
      const record = recordOf(method, notification);
      return record === undefined ? undefined : readRecord(dataset, record);
    },
    credits: RECORD_CREDITS,
    regrant: RECORD_REGRANT,
    signal: options.signal,
  });
}

/** @internal Shared `run.rejected_records` reader for `CrawlRun`, `CrawlRunView`, and `AttemptRun`. */
export function readCrawlRejectedRecords<I extends object, O>(
  crawlHost: CrawlReadHost,
  runId: string,
  ensureOpen: (operation: string) => void,
  dataset: Dataset<I, O>,
  options: RejectedRecordsOptions,
  reach: Reach,
): Sequence<RejectedRecord> {
  warnEntry(foxhoundOperations, "run.rejected_records");
  ensureOpen("run.rejected_records");
  const calls = crawlHost.calls;
  let take: (() => RejectedRecord | undefined) | undefined;
  return new Sequence({
    open: (opened) => {
      let bound: Promise<number> | undefined;
      const through = async (signal: AbortSignal | undefined): Promise<number | undefined> => {
        if (reach === "follows") return undefined;
        bound ??= calls
          .call("dataset.list", { runId }, { signal })
          .then(
            (list) => list.datasets.find((summary) => summary.name === dataset.name)?.rejected ?? 0,
          );
        return bound;
      };
      const reading = paged<RejectedRecords, RejectedRecord>(
        {
          read: async (read, signal) => {
            ensureOpen("run.rejected_records");
            const after = read ?? options.after;
            const last = await through(signal);
            const params = {
              runId,
              dataset: dataset.name,
              ...(after === undefined ? {} : { after }),
              ...(last === undefined ? {} : { through: last }),
            };
            return calls.call("run.rejected_records", params, { signal });
          },
          position: (page) => page.next,
          last: (page) => page.ended,
          items: (page) => page.records,
        },
        opened,
      );
      take = reading.take;
      return reading.stream;
    },
    itemOf: (method) => (method === FOLLOWED_VALUE ? take?.() : undefined),
    credits: REJECTED_CREDITS,
    regrant: REJECTED_REGRANT,
    signal: options.signal,
  });
}

/** @internal Shared `run.export` helper for `CrawlRun` and `CrawlRunView`. */
export async function exportCrawlDataset<I extends object, O>(
  crawlHost: CrawlReadHost,
  runId: string,
  ensureOpen: (operation: string) => void,
  dataset: Dataset<I, O>,
  options: ExportOptions,
): Promise<Export> {
  warnEntry(foxhoundOperations, "run.export");
  ensureOpen("run.export");
  const settings = settingsOnWire(options.settings);
  const project = crawlHost.connection.project();
  const params: RunExportParams = {
    runId,
    dataset: dataset.name,
    format: options.format,
    ...(options.compression === undefined ? {} : { compression: options.compression }),
    ...(options.wall === undefined ? {} : { wall: options.wall }),
    ...(settings === undefined ? {} : { settings }),
    ...(project === undefined ? {} : { project }),
  };
  const descriptor = await crawlHost.calls.call("run.export", params, {
    signal: options.signal,
  });
  return makeExport(crawlHost.connection, descriptor);
}

/** @internal Shared `run.export_static` helper for `CrawlRun` and `CrawlRunView`. */
export async function exportCrawlStatic(
  crawlHost: CrawlReadHost,
  runId: string,
  ensureOpen: (operation: string) => void,
  options: StaticExportOptions,
): Promise<StaticExport> {
  warnEntry(foxhoundOperations, "run.export_static");
  ensureOpen("run.export_static");
  const params: RunExportStaticParams = {
    runId,
    ...(options.path === undefined ? {} : { path: options.path }),
    ...(options.includeAssets === undefined ? {} : { includeAssets: options.includeAssets }),
    ...(options.maxPages === undefined ? {} : { maxPages: options.maxPages }),
    ...(options.maxBytes === undefined ? {} : { maxBytes: options.maxBytes }),
  };
  const descriptor = await crawlHost.calls.call("run.export_static", params, {
    signal: options.signal,
  });
  return makeStaticExport(crawlHost.connection, descriptor);
}

/** @internal Shared `run.outcomes` reader for `CrawlRun` and `CrawlRunView`. */
export function readCrawlOutcomes(
  crawlHost: CrawlReadHost,
  runId: string,
  ensureOpen: (operation: string) => void,
  options: OutcomesOptions,
): Sequence<CrawlRequestOutcome> {
  warnEntry(foxhoundOperations, "run.outcomes");
  ensureOpen("run.outcomes");
  const calls = crawlHost.calls;
  const kinds = options.kinds === undefined ? undefined : [...options.kinds];
  const labels =
    options.labels === undefined
      ? undefined
      : options.labels.map((label) => (typeof label === "string" ? label : label.name));
  const codes = options.codes === undefined ? undefined : [...options.codes];
  let take: (() => CrawlRequestOutcome | undefined) | undefined;
  return new Sequence({
    open: (opened) => {
      const reading = paged<CrawlRequestOutcomes, CrawlRequestOutcome>(
        {
          read: async (read, signal) => {
            ensureOpen("run.outcomes");
            const after: OutcomesAfter | undefined = read ?? options.after;
            const params: RunOutcomesParams = {
              runId,
              ...(kinds === undefined ? {} : { kinds }),
              ...(labels === undefined ? {} : { labels }),
              ...(codes === undefined ? {} : { codes }),
              ...(after === undefined ? {} : { after }),
            };
            return calls.call("run.outcomes", params, { signal });
          },
          position: (page) => page.next,
          last: (page) => page.ended,
          items: (page) => page.outcomes,
        },
        opened,
      );
      take = reading.take;
      return reading.stream;
    },
    itemOf: (method) => (method === FOLLOWED_VALUE ? take?.() : undefined),
    credits: REJECTED_CREDITS,
    regrant: REJECTED_REGRANT,
    signal: options.signal,
  });
}

/** @internal Shared `run.failed_requests` reader for `CrawlRun` and `CrawlRunView`. */
export async function readCrawlFailedRequests(
  crawlHost: CrawlReadHost,
  runId: string,
  ensureOpen: (operation: string) => void,
  options: FailedRequestsOptions,
): Promise<readonly CrawlRequestOutcome[]> {
  warnEntry(foxhoundOperations, "run.failed_requests");
  ensureOpen("run.failed_requests");
  const result = await crawlHost.calls.call(
    "run.failed_requests",
    { runId, blocked: options.blocked === true },
    { signal: options.signal },
  );
  return result.requests;
}

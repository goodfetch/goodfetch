// Foxhound's Connection type (ADRs 0078, 0090 and 0095): `Foxhound.connect()`
// finds Foxhound's executable, starts it as an Attached engine with exactly
// the program's environment map, and finishes `hello`, naming Foxhound,
// before it returns, so a Collie engine refuses it there with
// `not_in_product`. `startCrawl` starts a crawl from a `Crawl` value and
// serves the engine's `crawl_request.handle` requests to its handlers, or
// starts a code-free crawl from a `CrawlDeclaration` or an `extraction`.
// Everything else is the client package's common Connection, whose members
// `Collie` carries under the same names.
import {
  BaseConnection,
  RunNotFoundError,
  type ConnectOptions,
  type ConnectOverOptions,
  type HandlerlessStartOptions,
  type Limits,
  type Money,
  type Recording,
  type StartOptions,
} from "@goodfetch/collie-client";
import {
  fromWire,
  limitList,
  openEngine,
  openOver,
  refuseHandlersOnEdge,
  startCallOptions,
  timeoutOf,
  toWire,
  type ClientConnection,
  type PreparedRecording,
  type Transport,
  warnEntry,
} from "@goodfetch/collie-client/runtime";
import { BatchView, startBatchRun, type BatchRun, type StartBatchOptions } from "./batch.ts";
import { checkCrawlStartable, checkSeedPayloads, Crawl, crawlDeclaration } from "./crawl.ts";
import { attachWorkers, CrawlRun, handleHook, handleRequest, type CrawlHost } from "./crawl-run.ts";
import { CrawlRunView } from "./crawl-run-view.ts";
import { CrawlNotImportableError } from "./generated/errors.ts";
import {
  foxhoundOperations,
  type BatchInput,
  type CrawlDeclaration,
  type CrawlExtraction,
  type CrawlHookHandleParams,
  type CrawlHookHandled,
  type CrawlMapResult,
  type CrawlReadResult,
  type CrawlRequestHandleParams,
  type CrawlRequestHandled,
  type CrawlRunHandlerParams,
  type CrawlRunHandlerResult,
  type CrawlRunHookParams,
  type CrawlRunHookResult,
  type CrawlStartParams,
  type FoxhoundOperationTypes,
  type RunCompareQualityParams,
  type RunCompareQualityResult,
  type Seed,
} from "./generated/index.ts";
import {
  settingsOnWire,
  warnDeprecatedSettings,
  type CrawlSettings,
  type FoxhoundSettings,
} from "./generated/settings.ts";
import { foxhoundWire, type FoxhoundWireType } from "./generated/wire.ts";
import { foxhoundExtraHandlers, type FetchBackendHandler, type SinkHandler } from "./handlers.ts";
import { foxhound } from "./product.ts";
import { mapSite, type MapOptions } from "./map.ts";
import { readUrl, type ReadOptions } from "./read.ts";
import { prepareWorkers, spawnWorkers, type CrawlWorkers } from "./workers.ts";

/**
 * Foxhound's Limits (ADR 0080): Collie's, and Paid fetches, which only
 * Foxhound makes. A Paid fetch Limit set in code only caps them: a Paid
 * fetch is made only under a Limit a Client could not set (ADRs 0041, 0045).
 */
export interface FoxhoundLimits extends Limits {
  /** Paid fetches. */
  readonly paidFetches?: number | undefined;
  /** What each Usage kind may cost, in one currency. */
  readonly price?:
    | (NonNullable<Limits["price"]> & { readonly paidFetches?: Money | undefined })
    | undefined;
}

/**
 * The program's own Plugins of Foxhound's kinds, each registered under the
 * name settings choose it by (ADR 0104).
 */
interface FoxhoundHandlers {
  /** Its Fetch backends, by name. */
  readonly fetchBackends?: Readonly<Record<string, FetchBackendHandler>> | undefined;
  /** Its Sinks, by the name of the `sinks.<name>` entry each serves. */
  readonly sinks?: Readonly<Record<string, SinkHandler>> | undefined;
}

/** Options of `connectOver()`, with Foxhound's settings, Limits and handlers. */
export interface FoxhoundConnectOverOptions
  extends ConnectOverOptions<FoxhoundSettings>, FoxhoundHandlers {
  readonly limits?: FoxhoundLimits | undefined;
}

/** Options of `connect()`, with Foxhound's settings, Limits and handlers. */
export interface FoxhoundConnectOptions extends ConnectOptions<FoxhoundSettings>, FoxhoundHandlers {
  readonly limits?: FoxhoundLimits | undefined;
}

/** What starting a Run takes, with Foxhound's Limits. */
export interface FoxhoundStartOptions extends StartOptions {
  readonly limits?: FoxhoundLimits | undefined;
}

/** What starting a handler-less Run takes, with Foxhound's Limits. */
export interface FoxhoundHandlerlessStartOptions extends HandlerlessStartOptions {
  readonly limits?: FoxhoundLimits | undefined;
}

/** What starting a crawl takes (ADR 0093). */
export interface StartCrawlOptions {
  /** What the crawl starts from, at least one: `seed` requests and `sitemap` seeds. */
  readonly seeds: readonly [Seed, ...Seed[]];
  /** Names the Run for good: a start with an existing Run ID resumes the Run if it was interrupted, or returns it as it ended (`startedAs()` says which); the engine generates one when it is left out (ADR 0102). */
  readonly runId?: string | undefined;
  /** A Checkpoint path on the engine's machine to resume from while declaring this crawl's Hooks in code again (ADRs 0002 and 0104). Requires `runId`. */
  readonly checkpoint?: string | undefined;
  /** Its tags: at most 16, each at most 64 characters (ADR 0036). */
  readonly tags?: readonly string[] | undefined;
  /** Its own Limits (ADR 0080), Foxhound's Paid fetches included. */
  readonly limits?: FoxhoundLimits | undefined;
  /**
   * How long the Run may last, in milliseconds, overriding `timeout.run`
   * for this Run; `null` for no timeout (ADR 0080). A zero, negative or
   * non-integer value fails with `setting_invalid` before anything is sent.
   */
  readonly timeout?: number | null | undefined;
  /**
   * Its settings, Collie's and Foxhound's, nested by camelCase segment,
   * such as `{ crawl: { handler: { concurrency: 4 } } }` (ADRs 0083 and
   * 0093).
   */
  readonly settings?: CrawlSettings | undefined;
  /** Cancels the wait for `crawl.start` to answer. */
  readonly signal?: AbortSignal | undefined;
  /** When `false`, suppresses automatic transport resend across reconnects (ADR 0081). */
  readonly resend?: boolean | undefined;
  /** Optional client-side wait/dispatch timeout in milliseconds for `crawl.start`. */
  readonly dispatchTimeout?: number | undefined;
  /** Invoked once `crawl.start` has been written to the wire. */
  readonly onDispatch?: (() => void) | undefined;
  /** The Response recording the crawl replays or records (ADR 0105). */
  readonly recording?: Recording | undefined;
  /**
   * Spreads the crawl's handlers across `count` Node processes (default 1,
   * ADR 0024): `{ count, module, export? }` forks `count - 1` extra Node
   * processes that import `module` and read the `Crawl` from `export` (the
   * default export if omitted), each joining the Run via `crawl.serve`.
   * Starting more than 1 worker for a `Crawl` that cannot be imported fails
   * with `crawl_not_importable`.
   */
  readonly workers?: number | CrawlWorkers | undefined;
}

/**
 * A crawl with no handler in the program (ADR 0093): a reviewed
 * `CrawlDeclaration`, whose Labels follow links and extract Records into
 * its Datasets, or a code-free `extraction`, its one-Label shorthand (the
 * Label `page` and the Dataset `pages`). It is one or the other, never
 * both.
 */
export type CodeFreeCrawl =
  | (CrawlDeclaration & { readonly extraction?: never })
  | { readonly extraction: CrawlExtraction; readonly labels?: never };

/** What starting a code-free crawl takes: a crawl's options (without `workers`), and whether its Run outlives its program (ADR 0102). */
export interface StartCodeFreeCrawlOptions extends Omit<StartCrawlOptions, "workers"> {
  /**
   * Whether the Run outlives its program, on a Daemon: closing its value
   * then frees only the value, `finish()` waits for its end and `stop()`
   * stops it.
   */
  readonly detached?: boolean | undefined;
}

let open: (connection: ClientConnection) => Foxhound;
let runHandlerVia: (
  connection: Foxhound,
  crawl: Crawl,
  params: CrawlRunHandlerParams,
) => Promise<CrawlRunHandlerResult>;
let runHookVia: (
  connection: Foxhound,
  crawl: Crawl,
  params: CrawlRunHookParams,
) => Promise<CrawlRunHookResult>;
let prepareRecordingVia: (
  connection: Foxhound,
  recording: Recording | undefined,
) => Promise<PreparedRecording>;

/**
 * A Connection to a Foxhound engine (ADR 0095): the entry point (ADR 0078).
 * Each one is independent, and many may be open in one process. It belongs
 * to the realm that opened it: a `worker_threads` worker connects on its
 * own (ADR 0081). A helper typed for `Connection` takes it as it takes a
 * `Collie`.
 */
export class Foxhound extends BaseConnection<
  FoxhoundStartOptions,
  FoxhoundHandlerlessStartOptions
> {
  static {
    open = (connection) => new Foxhound(connection);
    runHandlerVia = (connection, crawl, params) => connection.#runHandler(crawl, params);
    runHookVia = (connection, crawl, params) => connection.#runHook(crawl, params);
    prepareRecordingVia = (connection, recording) =>
      connection.#connection.prepareRecording(recording);
  }

  readonly #connection: ClientConnection;
  readonly #crawlHost: CrawlHost;
  /** The crawls' Runs started on this Connection and not closed, by Run ID. */
  readonly #crawlRuns = new Map<string, CrawlRun>();
  /** The crawl starts not yet answered, whose work items may come before their answer is read. */
  readonly #starting = new Set<Promise<CrawlRun>>();
  /** Ephemeral `crawl.run_handler` calls currently in flight on this Connection, keyed by correlation request ID. */
  readonly #pendingRunHandlers = new Map<string, Crawl>();
  #nextRunHandlerId = 0;
  /** Ephemeral `crawl.run_hook` calls currently in flight on this Connection, keyed by correlation request ID. */
  readonly #pendingRunHooks = new Map<string, Crawl>();
  #nextRunHookId = 0;

  private constructor(connection: ClientConnection) {
    super(connection);
    this.#connection = connection;
    const calls = connection.caller<FoxhoundOperationTypes>(foxhoundWire);
    this.#crawlHost = {
      connection,
      calls,
      forget: (run) => {
        // A later start of the same Run ID holds its own entry.
        if (this.#crawlRuns.get(run.id()) === run) this.#crawlRuns.delete(run.id());
      },
    };
    connection.serve("crawl_request.handle", async (params, signal) =>
      this.#handle(
        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- the engine's requests are not validated beyond `hello`'s protocol version (STYLE.md): `crawl_request.handle` carries its params as the catalog types them, read in camelCase.
        fromWire(
          params,
          { type: "CrawlRequestHandleParams" satisfies FoxhoundWireType },
          foxhoundWire.types,
        ) as CrawlRequestHandleParams,
        signal,
      ),
    );
    connection.serve("crawl_hook.handle", async (params, signal) =>
      toWire(
        await this.#handleHook(
          // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- the engine's requests are not validated beyond `hello`'s protocol version (STYLE.md): `crawl_hook.handle` carries its params as the catalog types them, read in camelCase.
          fromWire(
            params,
            { type: "CrawlHookHandleParams" satisfies FoxhoundWireType },
            foxhoundWire.types,
          ) as CrawlHookHandleParams,
          signal,
        ),
        { type: "CrawlHookHandled" satisfies FoxhoundWireType },
        foxhoundWire.types,
      ),
    );
  }

  /**
   * Starts Foxhound's engine as an Attached engine and completes `hello`
   * before returning, so a project file that cannot be read
   * (`setting_invalid`, or `format_version_unsupported` for its version), a
   * missing executable (`engine_not_found`), a
   * Collie engine (`not_in_product`, whose details name the engine's
   * Product and version and whose `fix` is the install command) or a
   * refused version fails here, before any other call. An aborted `signal`
   * fails it with the signal's reason, leaving no engine behind.
   */
  static async connect(options: FoxhoundConnectOptions = {}): Promise<Foxhound> {
    return open(await openEngine(foxhound, options, foxhoundExtraHandlers(options)));
  }

  /**
   * Reads one URL directly as a single-seed code-free crawl without following
   * links, committing its Record to the Run's `pages` Dataset and answering
   * its metadata, requested formats, extracted fields and outcome in one round
   * trip. Refuses `dataset.records: false`, reserved `#`-prefixed top-level
   * fields and invalid XPath expressions before visiting the URL.
   *
   * @experimental
   */
  read(url: string, options: ReadOptions = {}): Promise<CrawlReadResult> {
    return readUrl(this.#connection, this.#crawlHost.calls, url, options);
  }

  /**
   * Maps allowed sitemaps and seed HTML without visiting candidates, returning
   * classified candidates, source statuses, and bounded omissions.
   *
   * @experimental
   */
  map(url: string, options: MapOptions = {}): Promise<CrawlMapResult> {
    return mapSite(this.#connection, this.#crawlHost.calls, url, options);
  }

  /**
   * Starts an indexed batch Run with an immutable input position per input,
   * returning outcomes in delivery order or pinned position-ordered snapshots.
   *
   * @experimental
   */
  startBatch(inputs: readonly BatchInput[], options: StartBatchOptions = {}): Promise<BatchRun> {
    return startBatchRun(this.#connection, this.#crawlHost, inputs, options);
  }

  /**
   * Opens a read-only view of the indexed batch Run `runId` names, with no
   * round trip and no writer lock (ADR 0103). Reads committed deliveries and
   * pinned snapshots without starting or resuming execution. Fails with
   * `closed` once the Connection is closed.
   */
  openBatch(runId: string): Promise<BatchView> {
    return this.#connection.openRunWith(
      "openBatch",
      (host) => new BatchView(host, runId, this.#crawlHost),
    );
  }

  /**
   * Compares field presence coverage, Record volume, blocked responses,
   * unavailable responses, and page failures across a bounded history window of
   * crawl Runs (`run.compare_quality`, spec #4752, #4849).
   *
   * @experimental
   */
  async compareQuality(
    params: RunCompareQualityParams,
    options: { readonly signal?: AbortSignal | undefined } = {},
  ): Promise<RunCompareQualityResult> {
    warnEntry(foxhoundOperations, "run.compare_quality");
    options.signal?.throwIfAborted();
    return this.#crawlHost.calls.call(
      "run.compare_quality",
      params,
      options.signal === undefined ? {} : { signal: options.signal },
    );
  }

  /**
   * Opens a read-only view of the crawl Run `runId` names, one another
   * program started, with no round trip (ADRs 0102 and 0103). The view takes
   * no writer lock and never resumes the Run; closing it frees only the view.
   * Fails with `closed` once the Connection is closed.
   */
  openCrawlRun(runId: string): Promise<CrawlRunView> {
    return this.#connection.openRunWith(
      "openCrawlRun",
      (host) => new CrawlRunView(host, runId, this.#crawlHost),
    );
  }

  /**
   * Starts a crawl from its seeds, and answers once its Run is started. The
   * engine then leases each work item to the program's handler as a
   * `crawl_request.handle` request, and the crawl's Run finishes once every
   * work item is done, or, with `crawl.keep_alive`, once `run.finish` lets
   * it and every work item is done. A Run ID works as `run.start`'s.
   *
   * With nothing set, a crawl obeys `robots.txt`, keeps one request in flight
   * per domain (`politeness.domain.concurrency: 1`) and waits at least one
   * second between starts (`politeness.domain.delay: 1000`); pressing harder
   * is set explicitly and recorded in the Run report's `weakened` and a
   * warning (ADR 0086).
   *
   * In a service, close the Run on `SIGINT` and `SIGTERM`: the SDK installs
   * no signal handler, and a signal that ends the process at once leaves
   * in-flight attempts counted as `handler_lost` against `crawl.retry.max`
   * on resume, whereas `close()` returns them uncounted (ADRs 0078, 0093).
   *
   * Each work item goes to the handler of its Label, on this process's
   * event loop (ADR 0093). Before anything is sent, a Label without a
   * handler fails with `label_unhandled`, and a seed, or a sitemap seed's
   * rule, whose Label's name `crawl` does not declare with `label_unknown`
   * (a seed carries its Label's name only), and a seed whose Payload its Label's schema
   * refuses with `payload_invalid`, naming each issue's path; the engine
   * checks each Payload again, its size too (ADR 0082). On an edge
   * runtime, whose request ends before the handlers would run, it fails
   * first with `edge_handlers_unsupported` (ADR 0049): the crawl runs as a
   * Recipe on the Daemon instead.
   *
   * @experimental
   */
  startCrawl(crawl: Crawl, options: StartCrawlOptions): Promise<CrawlRun>;
  /**
   * Starts a code-free crawl, one with no handler in the program, from its
   * seeds, and answers once its Run is started (ADR 0093): a reviewed
   * `CrawlDeclaration`, whose seeds follow `options.seeds`, or a code-free
   * `extraction`. Each seed names its Label by name. With `detached`, on a
   * Daemon, the Run outlives the program that started it. A start naming
   * both a declaration and an extraction fails with `setting_invalid`.
   *
   * @experimental
   */
  startCrawl(crawl: CodeFreeCrawl, options: StartCodeFreeCrawlOptions): Promise<CrawlRun>;
  async startCrawl(
    target: Crawl | CodeFreeCrawl,
    options: StartCrawlOptions & StartCodeFreeCrawlOptions,
  ): Promise<CrawlRun> {
    warnEntry(foxhoundOperations, "crawl.start");
    options.signal?.throwIfAborted();
    const crawl = target instanceof Crawl ? target : undefined;
    if (crawl !== undefined) {
      const runtime = this.#connection.edgeRuntime();
      if (runtime !== undefined) {
        refuseHandlersOnEdge({
          operation: "crawl.start",
          names: foxhound.operationNames,
          handlerKind: "crawl_handler",
          handlers: "the crawl's handlers",
          runtime,
        });
      }
    }
    const workerPlan = await prepareWorkers(options.workers);
    if (crawl === undefined && workerPlan !== undefined) {
      throw new CrawlNotImportableError(
        "a code-free crawl runs inside the engine and cannot be spread across worker processes",
        {
          fix: "Omit `workers` (or set `workers: 1`) when starting a CrawlDeclaration or CrawlExtraction.",
          details: { module: workerPlan.module, export: workerPlan.exportName },
        },
      );
    }
    const workerTarget = workerPlan === undefined ? undefined : this.#connection.workerTarget();
    if (workerPlan !== undefined && workerTarget === undefined) {
      throw new CrawlNotImportableError(
        "this Connection has no private endpoint or Daemon address for extra worker processes",
        {
          fix: "Connect to an Attached engine or a Daemon before starting a crawl with workers > 1.",
          details: { module: workerPlan.module, export: workerPlan.exportName },
        },
      );
    }
    if (crawl !== undefined) {
      checkCrawlStartable(crawl, options.seeds);
      await checkSeedPayloads(crawl, options.seeds);
    }
    const settings = settingsOnWire(options.settings);
    const limits = limitList(options.limits);
    const timeout = timeoutOf(options.timeout, "timeout.run");
    const detached = options.detached === true;
    const prepared = await this.#connection.prepareRecording(options.recording);
    const recordPath = prepared.recording?.mode === "record" ? prepared.recording.path : undefined;
    const callOptions = startCallOptions(options);
    // The start carries the project file `connect()` read (ADR 0083).
    const project = this.#connection.project();
    const params: CrawlStartParams = {
      ...crawlShape(target),
      seeds: [...options.seeds],
      ...(options.runId === undefined ? {} : { runId: options.runId }),
      ...(options.checkpoint === undefined ? {} : { checkpoint: options.checkpoint }),
      ...(options.tags === undefined ? {} : { tags: [...options.tags] }),
      ...(limits.length === 0 ? {} : { limits }),
      ...(timeout === undefined ? {} : { timeout }),
      ...(settings === undefined ? {} : { settings }),
      ...(prepared.recording === undefined ? {} : { recording: prepared.recording }),
      ...(prepared.recordingBytes === undefined ? {} : { recordingBytes: prepared.recordingBytes }),
      ...(project === undefined ? {} : { project }),
      ...(detached ? { detached } : {}),
    };
    const pool =
      workerPlan !== undefined && workerTarget !== undefined
        ? await spawnWorkers(workerPlan, workerTarget)
        : undefined;
    const starting = this.#connection.startRun(
      "crawl.start",
      () => {
        warnDeprecatedSettings(params.settings);
        return this.#crawlHost.calls.call("crawl.start", params, callOptions);
      },
      (host, started) => {
        const run = new CrawlRun(host, started, crawl, this.#crawlHost, detached, recordPath);
        this.#crawlRuns.set(run.id(), run);
        return run;
      },
    );
    this.#starting.add(starting);
    let run: CrawlRun;
    try {
      run = await starting;
    } catch (error) {
      await pool?.stop();
      throw error;
    } finally {
      this.#starting.delete(starting);
    }
    if (pool !== undefined) {
      if (run.startedAs() === "ended") {
        await pool.stop();
      } else {
        try {
          await pool.join(run.id());
          attachWorkers(run, () => pool.stop());
        } catch (error) {
          await pool.stop();
          await run.close();
          throw error;
        }
      }
    }
    return run;
  }

  /** Runs one ephemeral `crawl.run_handler` attempt on this Connection (ADR 0105). */
  async #runHandler(crawl: Crawl, params: CrawlRunHandlerParams): Promise<CrawlRunHandlerResult> {
    const requestId = `run-handler-${++this.#nextRunHandlerId}`;
    this.#pendingRunHandlers.set(requestId, crawl);
    try {
      return await this.#crawlHost.calls.call("crawl.run_handler", { ...params, requestId }, {});
    } finally {
      this.#pendingRunHandlers.delete(requestId);
    }
  }

  /** Runs one ephemeral `crawl.run_hook` call on this Connection (ADR 0105). */
  async #runHook(crawl: Crawl, params: CrawlRunHookParams): Promise<CrawlRunHookResult> {
    const requestId = `run-hook-${++this.#nextRunHookId}`;
    this.#pendingRunHooks.set(requestId, crawl);
    try {
      return await this.#crawlHost.calls.call("crawl.run_hook", { ...params, requestId }, {});
    } finally {
      this.#pendingRunHooks.delete(requestId);
    }
  }

  /** Answers a `crawl_request.handle` request with the handler of its crawl's Run. */
  async #handle(
    request: CrawlRequestHandleParams,
    signal: AbortSignal,
  ): Promise<CrawlRequestHandled> {
    const pendingCrawl = this.#pendingRunHandlers.get(request.crawlRequest.id);
    if (pendingCrawl !== undefined) {
      this.#pendingRunHandlers.delete(request.crawlRequest.id);
      const ephemeral = new CrawlRun(
        this.#connection.runHost(),
        { runId: request.runId, lifecycle: "running", startedAs: "new", needs: "foxhound" },
        pendingCrawl,
        this.#crawlHost,
        true,
      );
      return handleRequest(ephemeral, request, signal);
    }
    if (!this.#crawlRuns.has(request.runId)) {
      await Promise.allSettled(this.#starting);
    }
    const run = this.#crawlRuns.get(request.runId);
    if (run === undefined) {
      throw new RunNotFoundError(
        `the crawl request ${request.crawlRequest.id} names the Run ${request.runId}, which no crawl started on this Connection runs`,
        { details: { run_id: request.runId } },
      );
    }
    return handleRequest(run, request, signal);
  }

  /** Answers a `crawl_hook.handle` request with the Hook of its crawl's Run. */
  async #handleHook(
    request: CrawlHookHandleParams,
    signal: AbortSignal,
  ): Promise<CrawlHookHandled> {
    const pendingCrawl = this.#pendingRunHooks.get(request.crawlRequest.id);
    if (pendingCrawl !== undefined) {
      this.#pendingRunHooks.delete(request.crawlRequest.id);
      const ephemeral = new CrawlRun(
        this.#connection.runHost(),
        { runId: request.runId, lifecycle: "running", startedAs: "new", needs: "foxhound" },
        pendingCrawl,
        this.#crawlHost,
        true,
      );
      return handleHook(ephemeral, request, signal);
    }
    if (!this.#crawlRuns.has(request.runId)) {
      await Promise.allSettled(this.#starting);
    }
    const run = this.#crawlRuns.get(request.runId);
    if (run === undefined) {
      throw new RunNotFoundError(
        `the Hook call \`${request.hook}\` names the Run ${request.runId}, which no crawl started on this Connection runs`,
        { details: { run_id: request.runId } },
      );
    }
    return handleHook(run, request, signal);
  }
}

/** What `crawl.start` takes for `target`: a crawl's Labels, Datasets and Hooks, a declaration or an extraction. */
function crawlShape(
  target: Crawl | CodeFreeCrawl,
): Pick<CrawlStartParams, "labels" | "datasets" | "hooks" | "declaration" | "extraction"> {
  if (target instanceof Crawl) return crawlDeclaration(target);
  if (target.labels === undefined) return { extraction: target.extraction };
  // A value typed loosely may name both: each goes as its own, and the
  // engine refuses the start with `setting_invalid`.
  const { extraction, ...declaration } = target;
  return { declaration, ...(extraction === undefined ? {} : { extraction }) };
}

/**
 * Opens a Foxhound Connection over `transport`, such as the Scripted
 * engine's in-memory player in a program's tests (ADR 0069): the same
 * Connection as `connect()`'s, with no process behind it. Programs reach it
 * through `@goodfetch/foxhound/testing`.
 */
export async function connectOver(
  transport: Transport,
  options: FoxhoundConnectOverOptions = {},
): Promise<Foxhound> {
  return open(await openOver(foxhound, transport, options, foxhoundExtraHandlers(options)));
}

/**
 * Opens a Foxhound Connection for `TestEngine` with default empty-recording
 * replay enabled (ADR 0105). Internal to this package; programs reach it
 * through `TestEngine.start()`.
 */
export async function connectTestEngine(options: FoxhoundConnectOptions): Promise<Foxhound> {
  const connection = await openEngine(foxhound, options, foxhoundExtraHandlers(options));
  connection.enableEmptyReplayByDefault();
  return open(connection);
}

/**
 * Sends `crawl.run_handler` on `connection` while routing the engine's single
 * `crawl_request.handle` call to `crawl` (ADR 0105). Internal to `test-engine.ts`.
 */
export function runHandlerOn(
  connection: Foxhound,
  crawl: Crawl,
  params: CrawlRunHandlerParams,
): Promise<CrawlRunHandlerResult> {
  return runHandlerVia(connection, crawl, params);
}

/**
 * Sends `crawl.run_hook` on `connection` while routing the engine's single
 * `crawl_hook.handle` call to `crawl` (ADR 0105). Internal to `test-engine.ts`.
 */
export function runHookOn(
  connection: Foxhound,
  crawl: Crawl,
  params: CrawlRunHookParams,
): Promise<CrawlRunHookResult> {
  return runHookVia(connection, crawl, params);
}

/**
 * Prepares a Response recording via `ClientConnection.prepareRecording` on
 * `connection` (ADR 0105). Internal to `test-engine.ts`.
 */
export function prepareRecordingOn(
  connection: Foxhound,
  recording: Recording | undefined,
): Promise<PreparedRecording> {
  return prepareRecordingVia(connection, recording);
}

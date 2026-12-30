// The Connection every Product's Connection type is built on (ADRs 0078
// and 0095): it opens with `hello`, naming the Product the Client needs and
// its version, and holds the engine's answer; it starts Runs and closes them
// before itself; and once closed, every call fails with `closed`. The only
// check of the engine's answers is the protocol version's (STYLE.md). A
// Product's package reaches its own operations, streams and Run type
// through it, and serves the engine's requests to its program's handlers.
import { readFile } from "node:fs/promises";
import { isAbsolute, resolve as resolvePath } from "node:path";
import { AttachedEngine, type EngineExit } from "./attached-engine.ts";
import type { CallOptions, Caller, OperationTypes } from "./caller.ts";
import { errorOfReply, type ErrorClasses } from "./errors.ts";
import { isRecord, META, type MessageId } from "./framing.ts";
import {
  markLocalValidation,
  runtimeMessage,
  spelledOperation,
  type ErrorLimit,
  type OperationNames,
} from "./goodfetch-error.ts";
import {
  CallCancelledError,
  ClosedError,
  CollieOperations,
  collieOperations,
  DaemonUnreachableError,
  DeadlineExceededError,
  EngineExitedError,
  EngineOutputInvalidError,
  GoodfetchError,
  PRODUCT_VERSION,
  PROTOCOL_VERSION,
  ProtocolVersionUnsupportedError,
  RecordingInvalidError,
  ReplayNotAllowedError,
  type CollieOperationTypes,
  type ConvertParams,
  type ConvertResult,
  type DaemonEndpoint,
  type EdgeRuntime,
  type HelloParams,
  type HelloResult,
  type LogLevel,
  type CatalogRunStartParams,
  type CatalogTarget,
  type Product,
  type ProjectSettings,
  type RecipeStartParams,
  type Recording,
  type RunLimit,
  type RunStartParams,
  type RunStarted,
  type SdkHandlerOptions,
  type SdkHandlerSpec,
  type SettingsExplanation,
  type UsageSetParams,
} from "./generated/index.ts";
import type { JSONValue } from "./json.ts";
import { TIMEOUT_CONNECT, type ProjectFile } from "./project-file.ts";
import { limitList, type Limits } from "./limits.ts";
import { logEngineEvent, logLevelOf, type Logger } from "./logger.ts";
import { collieWire, type CollieWireType } from "./generated/wire.ts";
import { rawCall, type RawCallOptions, type RawParams } from "./raw-call.ts";
import { warnEntry } from "./markers.ts";
import { holdInRealm } from "./realm.ts";
import { timeoutOf } from "./handle.ts";
import { TIMED_OUT, within } from "./within.ts";
import { Run, type RunHost } from "./run.ts";
import { RunView } from "./run-view.ts";
import { Identities } from "./identities.ts";
import { Schedules } from "./schedules.ts";
import { SECRETS_RESOLVE, serveSecretResolver, type SecretResolver } from "./secrets.ts";
import { settingsOnWire, warnDeprecatedSettings, type RunSettings } from "./generated/settings.ts";
import { MAX_LISTENER_QUEUE } from "./listeners.ts";
import type { SettingsOnWire } from "./settings.ts";
import { SharedSubscription } from "./shared-subscription.ts";
import {
  Channel,
  phaseExceeded,
  type ChannelBounds,
  type ChannelOpenOptions,
  type ClientDeadline,
  type OperationClasses,
  type Transport,
  type TransportEnd,
} from "./rpc.ts";
import { declaredHandlers, serveSdkHandlers } from "./sdk-handlers.ts";
import {
  carry,
  extractTraceContext,
  traceContextHooks,
  type TraceContext,
  type TraceContextRunner,
  type TraceContextSource,
} from "./trace-context.ts";
import { openEventsStream, type RedirectedEventsChannel } from "./stream.ts";
import { normalizeRedirectUrl } from "./remote-address.ts";
import { openWebSocket } from "./websocket-transport.ts";
import { WEBSOCKET_SUBPROTOCOL } from "./generated/connection.ts";
import { fromWire, toWire, type Wire, type WireTypes } from "./wire.ts";

/** How long opening waits for `hello`'s answer when `connect()`'s `timeout` is left out: `timeout.connect`'s default (ADR 0083). */
const CONNECT_TIMEOUT = 30_000;
/** How long `close()` waits for an Attached engine to stop: `timeout.close`'s default (ADR 0080). */
const CLOSE_TIMEOUT = 30_000;
/** How long an ended transport waits for its engine's exit status before reporting without it. */
const EXIT_GRACE = 2_000;
/** The notification that carries one of the engine's log events, `goodfetch-protocol`'s `log::LOG`. */
const LOG = "$/log";
/** What failed for a call on a closed Connection (ADR 0079's layout). */
const CLOSED = "this Connection is closed";
/** What failed for a call a Daemon's dropped Connection ended (ADR 0079's layout). */
const DROPPED = "the engine ended the Connection before it answered";
const CONNECT_AGAIN = "Connect again: a closed Connection never reopens.";

/** The engine a Connection reached, fixed when it opened (G6). It never holds a Daemon's token. */
export interface EngineInfo {
  /** How it is reached: an Attached engine the Connection started, the Daemon of this machine, or a remote Daemon. */
  readonly kind: "attached" | "daemon" | "remote";
  /** The engine's Product: `foxhound` serves a Collie Connection too (ADR 0095). A newer one is kept. */
  readonly product: Product | (string & {});
  /** The engine's Product version, reported, never compared (ADR 0090). */
  readonly version: string;
  /** The protocol version `major.minor` it speaks. */
  readonly protocolVersion: string;
  /** The project file `connect()` read and carries to the engine (ADR 0083), by its absolute path, or `null` when it read none. */
  readonly projectFile: string | null;
  /** The Goodfetch home the engine runs in, or `null` for a remote Daemon, or when none is known. */
  readonly home: string | null;
  /** The executable started, or `null` when none was. */
  readonly enginePath: string | null;
  /** Where a Daemon was reached: a remote one's URL, or this machine's socket path or loopback address; `null` for an Attached engine. */
  readonly url: string | null;
  /** Why `auto` ran another engine than the Daemon it found, and what to do; `null` when it ran the one it chose. */
  readonly fallback: { readonly cause: string; readonly fix: string } | null;
}

/** How a Connection's engine was reached, which `engine()` reports. */
export interface Reached {
  readonly kind: EngineInfo["kind"];
  readonly home: string | null;
  readonly url: string | null;
  /** Why `auto` ran this engine in place of the Daemon it found (ADR 0098); none when left out. */
  readonly fallback?: EngineInfo["fallback"] | undefined;
}

/** What a Daemon's `hello` takes beyond an Attached engine's. */
export interface DaemonHello {
  /** The Daemon's token, which `hello` carries and nothing else holds. */
  readonly token: string;
  /** What fails the opening when the Daemon closes the Connection before it answers `hello`. */
  readonly closedAtHello: () => Error;
}

/**
 * How a Connection to a remote Daemon reaches it again once its link drops
 * (spec 606): within `timeout.connect` of the drop, it greets the Daemon
 * with the same `hello`, resubscribes after the last event it read, and
 * sends again each call in flight whose operation is a read or an
 * idempotent write; an Effect in flight fails with `connection_lost`.
 */
export interface Reconnect {
  /** Each operation's class by its catalog name (ADR 0011). */
  readonly operationClasses: OperationClasses;
  /** Opens a new link to the Daemon; `signal` aborts once the attempt is given up. */
  readonly reopen: (signal: AbortSignal) => Promise<Transport>;
}

/** What starting a Run takes (ADR 0102). */
export interface StartOptions {
  /**
   * Names the Run for good: a start with an existing Run ID resumes the Run
   * if it was interrupted, or returns it as it ended (`startedAs()` says
   * which), and the engine generates one when it is left out. A Run another
   * engine writes fails with `run_in_use`, one begun with other inputs with
   * `run_conflict`, and an ID off its pattern with `run_id_invalid`.
   */
  readonly runId?: string | undefined;
  /** Its tags: at most 16, each at most 64 characters (ADR 0036). */
  readonly tags?: readonly string[] | undefined;
  /**
   * The Run's Limits (ADR 0080), which only lower: starting an existing
   * Run again with the values it began with changes nothing, a lower one
   * lowers its Limit, and a higher one fails with `limit_raise_refused`.
   * An amount the SDK cannot turn exactly fails with `setting_invalid`
   * before anything is sent.
   */
  readonly limits?: Limits | undefined;
  /**
   * The Run's own settings (ADR 0083), which its Sessions and pages
   * inherit, nested by camelCase segment, such as
   * `{ timeout: { navigation: 30_000 } }`.
   */
  readonly settings?: RunSettings | undefined;
  /**
   * How long the Run may last, in milliseconds, at least 1, as
   * `timeout.run` for this Run (ADR 0080): left out for the setting's
   * value, `null` for none. Past it, the Run stops with a Checkpoint,
   * resumable, and a start that resumes it counts its own on a fresh clock
   * (ADR 0102). Any other number fails with `setting_invalid` before
   * anything is sent.
   */
  readonly timeout?: number | null | undefined;
  /**
   * The Plan file the Run follows, relative to the program's working
   * directory (ADR 0091): an input of the Run, so a start that names the Run
   * again with another fails with `run_conflict`.
   */
  readonly plan?: string | undefined;
  /**
   * The Response recording the Run replays or records, a WARC file on the
   * program's machine (ADR 0105): an input of the Run, as `plan` is.
   */
  readonly recording?: Recording | undefined;
  /**
   * The third-party Plugins, by name, whose change since the Run last ran a
   * start that resumes it accepts (ADR 0033), where it would otherwise refuse
   * the resume.
   */
  readonly acceptPluginChange?: readonly string[] | undefined;
  /**
   * Optional Group member pin in a Daemon group (ADR 0055): the Lead Daemon
   * places the Run on this named Group member when eligible.
   */
  readonly groupMember?: string | undefined;
  /**
   * Gives the start up when it aborts: a start not yet sent is never sent,
   * and one in flight is cancelled with `$/cancel`. The start fails with the
   * signal's reason.
   */
  readonly signal?: AbortSignal | undefined;
  /**
   * When `false`, suppresses automatic transport resend across reconnects
   * (ADR 0081). Defaults to `true` for direct single-Run starts.
   */
  readonly resend?: boolean | undefined;
  /**
   * Optional client-side wait/dispatch timeout in milliseconds for the start
   * RPC call (bounds queued wait behind `max_calls_in_flight` or `hello`
   * without altering `timeout.run`).
   */
  readonly dispatchTimeout?: number | undefined;
  /**
   * Invoked once the start RPC request has been written to the wire (never
   * called if rejected locally or expired while queued).
   */
  readonly onDispatch?: (() => void) | undefined;
}

/** What every start takes, a Run its program drives or a handler-less one. */
type CommonStartOptions = Omit<StartOptions, "plan" | "acceptPluginChange">;

/**
 * What starting a handler-less Run takes, a Recipe's or a code-free catalog
 * run's (ADRs 0036 and 0102): a start's options but its Plan file, its
 * Plugin changes and its signal, and whether it outlives its program.
 */
export interface HandlerlessStartOptions extends CommonStartOptions {
  /**
   * Whether the Run outlives its program: closing its value then frees
   * only the value, `finish()` waits for its end and `stop()` stops it.
   */
  readonly detached?: boolean | undefined;
}

/** How an extra worker process reaches this Connection's engine (ADR 0024). */
export type WorkerTarget =
  | { readonly kind: "private"; readonly address: DaemonEndpoint; readonly tokenFile: string }
  | { readonly kind: "daemon"; readonly address: DaemonEndpoint; readonly token: string }
  | { readonly kind: "remote"; readonly url: string; readonly token: string };

export interface ClientConnectionOptions extends SdkHandlerOptions {
  /** The bytes to the engine. */
  readonly transport: Transport;
  /** The Attached engine whose stdio `transport` is, when the Connection started one. */
  readonly engine?: AttachedEngine | undefined;
  /** How the engine was reached; an Attached engine with no home known when left out. */
  readonly reached?: Reached | undefined;
  /** How an extra worker process reaches the same Daemon, when connected to one. */
  readonly workerTarget?: WorkerTarget | undefined;
  /** The Daemon's token and what its closing at `hello` fails with, when the engine is a Daemon. */
  readonly daemon?: DaemonHello | undefined;
  /** How a remote Daemon is reached again once the link drops; a dropped link ends the Connection when left out. */
  readonly reconnect?: Reconnect | undefined;
  /** The Product the Client needs, which `hello` names. */
  readonly needs: Product;
  /** The error class of each code the Client's Product knows. */
  readonly errorClasses: ErrorClasses;
  /**
   * Each of the Client's Product's operations' names in TypeScript form,
   * which heads the runtime's own errors of a call (ADR 0079).
   */
  readonly operationNames: OperationNames;
  /** What the Connection lets wait before it refuses a new call; the defaults when left out. */
  readonly bounds?: ChannelBounds | undefined;
  /** How many events each listener of published events holds in its own queue, already checked: `MAX_LISTENER_QUEUE` when left out. */
  readonly listenerQueue?: number | undefined;
  /** Cancels the opening: `open` rejects with its reason once the transport and its engine are ended. */
  readonly signal?: AbortSignal | undefined;
  /** The Client connection's Limits, in the wire's form, set once `hello` is answered. */
  readonly limits?: readonly RunLimit[] | undefined;
  /** The Connection's own settings (ADR 0083), in the wire's form, which `hello` carries. */
  readonly settings?: SettingsOnWire | undefined;
  /**
   * How long `hello` waits for its answer, already checked by `timeoutOf`:
   * `timeout.connect`'s 30 s when left out, none for `null`.
   */
  readonly timeout?: number | null | undefined;
  /**
   * When `timeout` started counting, for a `hello` that follows a wait the
   * same `timeout.connect` bounds, as for the pick a Daemon hands over to
   * (ADR 0098); as `hello` is sent when left out.
   */
  readonly connectStartedAt?: number | undefined;
  /**
   * The project file `connect()` read (ADR 0083), which each Run's start
   * and `config.explain` carry, and whose `timeout.connect` bounds `hello`
   * when `timeout` is left out; none when left out.
   */
  readonly project?: ProjectFile | undefined;
  /**
   * The host's logger, which gets a start that resumed a Run at info and
   * one that found it ended at warning, and the engine's log events at the
   * level it records (`logLevelOf`), read at `open` and again when a Run
   * starts.
   */
  readonly logger?: Logger | undefined;
  /** Additional Plugin-kind SDK handler names declared in `hello.handlers` (e.g. Foxhound's `fetch` and `sink`). */
  readonly extraHandlers?: Readonly<Record<string, readonly string[]>> | undefined;
  /** Additional incoming method servers registered before `hello` (e.g. Foxhound's `fetch.request` and `sink.*`). */
  readonly extraServed?: Readonly<Record<string, Served>> | undefined;
  /** Answers `caller:<name>` Secret references at the moment of use (ADR 0092). */
  readonly resolveSecret?: SecretResolver | undefined;
  /** Product-specific SDK handler specs (defaults to Collie's `SDK_HANDLER_SPECS`). */
  readonly handlerSpecs?: readonly SdkHandlerSpec[] | undefined;
  /** Product-specific wire types for handler params/results (defaults to `collieWire.types`). */
  readonly wireTypes?: WireTypes | undefined;
  /** The edge runtime detected at `connect()` and held on this Connection (ADR 0049). */
  readonly edgeRuntime?: EdgeRuntime | undefined;
}

/** What serves one kind of the engine's requests: it answers the result, or throws the error to answer. */
export type Served = (params: unknown, signal: AbortSignal) => Promise<unknown>;

/** A call the engine streams to, as many notifications as its Client grants credits for. */
export interface Stream {
  /** The call's JSON-RPC request ID, when opened directly on a `ClientConnection`. */
  readonly id?: MessageId;
  /** Its answer, once the engine has sent what it streams. */
  readonly result: Promise<unknown>;
  /** Lets the engine send `credits` more notifications. */
  grant(credits: number): void;
  /** Sends a client-to-engine notification (such as `$/seeds`), when opened directly on a `ClientConnection`. */
  notify?(method: string, params: unknown): void;
}

/** The common Connection under each Product's Connection type. */
export class ClientConnection implements AsyncDisposable {
  readonly #channel: Channel;
  readonly #engine: AttachedEngine | undefined;
  readonly #logger: Logger | undefined;
  readonly #operations: CollieOperations;
  readonly #runs = new Set<Run>();
  readonly #runHost: RunHost;
  readonly #served = new Map<string, Served>();
  /** The level of the engine's logs the engine was last told, by `hello` or `connection.set_log_level`. */
  #logLevel: LogLevel;
  readonly #reached: Reached;
  readonly #options: ClientConnectionOptions;
  readonly #project: ProjectFile | undefined;
  readonly #edgeRuntime: EdgeRuntime | undefined;
  readonly #operationNames: OperationNames;
  #info: EngineInfo | undefined;
  /** How an extra worker process reaches this Connection's engine (ADR 0024). */
  #workerTarget: WorkerTarget | undefined;
  /** The engine instance the last `hello` answered, which the events read since were published by. */
  #engineInstance: string | undefined;
  /** Aborted once the Connection closes its link, which then ends it rather than reaching the engine again. */
  readonly #closingLink = new AbortController();
  /** Aborted when the Connection closes to cancel any open redirected streams immediately. */
  readonly #closingStreams = new AbortController();
  #ended = false;
  #closing: Promise<void> | undefined;
  /** Reads the Trace context each call the program makes carries (ADR 0132), set after `hello`, before the first post-`hello` call. */
  #traceContext: TraceContextSource = () => undefined;
  /** Runs incoming SDK handler calls under the request's `_meta` Trace context (ADR 0132). */
  #traceRunner: TraceContextRunner = (_context, work) => work();
  /** Whether Runs started without `recording` replay an empty recording (ADR 0105 `TestEngine`). */
  #defaultEmptyReplay = false;
  /** The Schedules of the engine's major (spec 589), reached without a round trip. */
  readonly schedules: Schedules;
  /** The Saved identities of the engine's major (ADRs 0035 and 0056), reached without a round trip. */
  readonly identities: Identities;

  private constructor(options: ClientConnectionOptions) {
    this.#engine = options.engine;
    this.#options = options;
    this.#reached = options.reached ?? { kind: "attached", home: null, url: null };
    this.#workerTarget = options.workerTarget;
    this.#project = options.project;
    this.#edgeRuntime = options.edgeRuntime;
    this.#logger = options.logger;
    this.#logLevel = logLevelOf(options.logger);
    const { errorClasses, operationNames } = options;
    this.#operationNames = operationNames;
    this.#channel = new Channel(
      options.transport,
      {
        ended: (end) => this.#endedWith(end),
        failure: (error) => errorOfReply(error, errorClasses),
        operationNames,
        serve: (method, params, signal) => this.#served.get(method)?.(params, signal),
        notified: (method, params) => {
          if (method === LOG) {
            logEngineEvent(this.#logger, params);
          }
        },
      },
      options.bounds,
    );
    const calls = this.caller<CollieOperationTypes>(collieWire);
    this.#operations = new CollieOperations(calls);
    this.#runHost = {
      connection: this,
      calls,
      raw: (operation, params, callOptions) => this.#raw(operation, params, callOptions),
      reachable: () => !this.#ended,
      stream: (method, params, opened) => this.stream(method, params, opened),
      published: new SharedSubscription(
        (opened, runId) => this.#subscribe(opened, runId),
        this.#logger,
        options.listenerQueue ?? MAX_LISTENER_QUEUE,
      ),
      forget: (run) => this.#runs.delete(run),
      operationNames,
      logger: this.#logger,
    };
    this.schedules = new Schedules({
      calls,
      raw: (operation, params, callOptions) => this.#raw(operation, params, callOptions),
      ensureOpen: (operation) => {
        this.#openOrThrow(operation);
      },
    });
    this.identities = new Identities({
      calls,
      ensureOpen: (operation) => {
        this.#openOrThrow(operation);
      },
    });
    for (const [wireMethod, served] of serveSdkHandlers(
      options,
      errorClasses,
      () => this.#traceRunner,
      options.wireTypes ?? collieWire.types,
      options.handlerSpecs,
    )) {
      this.serve(wireMethod, served);
    }
    if (options.extraServed !== undefined) {
      for (const [method, handler] of Object.entries(options.extraServed)) {
        this.serve(method, (rawParams, signal) =>
          this.#traceRunner(extractTraceContext(rawParams), () => handler(rawParams, signal)),
        );
      }
    }
    if (options.resolveSecret !== undefined) {
      this.#served.set(SECRETS_RESOLVE, serveSecretResolver(options.resolveSecret));
    }
    holdInRealm(this);
  }

  /**
   * Opens a Connection over `transport`, finishes `hello` and sets its
   * Limits before it returns: a refused Product, protocol version or Limit
   * fails here, as does an aborted `signal`, with its reason, and a `hello`
   * unanswered within `timeout`, with `deadline_exceeded`; the transport
   * and its engine are ended before it rejects.
   */
  static async open(options: ClientConnectionOptions): Promise<ClientConnection> {
    const connection = new ClientConnection(options);
    try {
      const hooksLoading = traceContextHooks();
      await connection.#hello(options);
      const hooks = await hooksLoading;
      connection.#traceContext = hooks.source;
      connection.#traceRunner = hooks.run;
      await connection.#setLimits(options.limits ?? [], options.signal);
    } catch (error) {
      await connection.#end();
      throw error;
    }
    // Only an engine that answered `hello` is reached again: one that closes
    // the link before it answers refuses the Client, as for a wrong token.
    if (options.reconnect !== undefined) {
      connection.#reconnectWith(options.reconnect, options);
    }
    return connection;
  }

  /**
   * Reaches the engine again through `reconnect` whenever the link drops,
   * within `timeout.connect` of the drop, greeting it with the same `hello`
   * and setting the Client connection's Limits again (spec 606).
   */
  #reconnectWith(reconnect: Reconnect, options: ClientConnectionOptions): void {
    const { operationClasses, reopen } = reconnect;
    const limits = options.limits ?? [];
    this.#channel.relinkWith({
      resends: (method) => {
        const operationClass = operationClasses[method];
        return operationClass === "read" || operationClass === "idempotent_write";
      },
      within: connectLimit(options.timeout, options.project)?.value ?? null,
      signal: this.#closingLink.signal,
      reopen,
      greet: async (call) => {
        const answer = await call("hello", this.#helloParams(options));
        this.#greeted(answer);
        for (const limit of limits) {
          await call("usage.set", usageSetParams(limit));
        }
        this.#logger?.info(
          `The Connection reached the engine at ${this.#reached.url ?? "its address"} again after its link dropped.`,
          { url: this.#reached.url },
        );
      },
      gaveUp: (cause) =>
        new ClosedError(
          runtimeMessage(
            `the Connection's link to the engine dropped, and reaching the engine again failed within ${TIMEOUT_CONNECT}`,
            { fix: CONNECT_AGAIN },
          ),
          { fix: CONNECT_AGAIN, cause },
        ),
    });
  }

  /**
   * `events.subscribe`, optionally scoped to `runId` (ADR 0055): preserves
   * `run_id` alongside `after` across relinks, follows single-hop
   * `StreamRedirect` for Run-scoped Subscriptions, and re-issues on the main
   * Connection if a redirected Subscription drops mid-stream (spec 606).
   */
  #subscribe(opened: ChannelOpenOptions, runId?: string): Stream {
    // It belongs to no one caller, so it carries no Trace context (ADR 0132).
    return this.#openEventsSubscribe(runId === undefined ? {} : { run_id: runId }, opened);
  }

  /**
   * Opens an `events.subscribe` stream with relink param preservation,
   * single-hop `StreamRedirect` / `run_moved` handling, and mid-stream primary
   * re-issue (ADR 0055).
   */
  #openEventsSubscribe(
    params: Readonly<Record<string, unknown>>,
    options: ChannelOpenOptions,
  ): Stream {
    this.#openOrThrow("events.subscribe");
    const signal =
      options.signal === undefined
        ? this.#closingStreams.signal
        : AbortSignal.any([options.signal, this.#closingStreams.signal]);
    return openEventsStream(this.#channel, {
      params,
      signal,
      notified: options.notified,
      engineInstance: () => this.#engineInstance,
      isPrimaryClosed: () => this.#ended || this.#closing !== undefined,
      redirect: (url, originalError, redirectSignal) =>
        this.#openRedirectChannel(url, { signal: redirectSignal }, originalError),
    });
  }

  /** The engine reached. */
  engine(): EngineInfo {
    if (this.#info === undefined) {
      throw new TypeError("invariant: an open Connection has finished its hello");
    }
    return this.#info;
  }

  /** How an extra worker process reaches this Connection's engine, if available (ADR 0024). */
  workerTarget(): WorkerTarget | undefined {
    return this.#workerTarget;
  }

  /**
   * The project file `connect()` read (ADR 0083), as each Run's start and
   * `config.explain` carry it; none when it read none.
   */
  project(): ProjectSettings | undefined {
    return this.#project?.carried;
  }

  /**
   * The edge runtime detected at `connect()` and held on this Connection, or
   * `undefined` off one (ADR 0049).
   */
  edgeRuntime(): EdgeRuntime | undefined {
    return this.#edgeRuntime;
  }

  /**
   * Marks this Connection as belonging to a `TestEngine` (ADR 0105): every Run
   * started without `recording` replays an empty recording so no site is reached.
   */
  enableEmptyReplayByDefault(): void {
    this.#defaultEmptyReplay = true;
  }

  /**
   * Prepares the Response recording input for a Run's start or `crawl.run_handler`
   * (ADR 0105): reads replay bytes on the program's machine or applies `TestEngine`'s
   * empty replay default.
   */
  prepareRecording(recording: Recording | undefined): Promise<PreparedRecording> {
    return prepareRecording(recording, this.#defaultEmptyReplay, this.#info?.kind === "remote");
  }

  /** The RunHost underlying this Connection, for Product packages building ephemeral Runs. */
  runHost(): RunHost {
    return this.#runHost;
  }

  /**
   * Leaving the scope or `close()` stops the Run with a Checkpoint.
   * `finish()` ends it.
   *
   * In a service, close the Run on `SIGINT` and `SIGTERM`: the SDK installs
   * no signal handler, and a signal the program does not handle ends it as a
   * crash would (ADRs 0078, 0093).
   *
   * Starts a Run its program drives, and answers once it is started. A Run
   * ID names the Run for good, and a start under one acts on what the Run
   * index holds (ADR 0102): no such Run begins it, `new`; an interrupted
   * Run, stopped, failed, or running with no live writer, resumes from its
   * committed state at the next run epoch, `resumed`, as `run.resume` does;
   * a finished Run is answered as it ended with no handler called, `ended`.
   * A Run live with a writer, in this engine or another, fails with
   * `run_in_use`; a Run started with other inputs or by another caller with
   * `run_conflict` listing each difference; a Run the Run index lists whose
   * state is missing or unreadable with `run_state_unavailable`, never
   * starting afresh.
   *
   * @experimental
   */
  async start(options: StartOptions = {}): Promise<Run> {
    warnEntry(collieOperations, "run.start");
    const prepared = await prepareRecording(
      options.recording,
      this.#defaultEmptyReplay,
      this.#info?.kind === "remote",
    );
    const params = startParams(options, this.project(), prepared);
    const callOptions = startCallOptions(options);
    const recordPath = prepared.recording?.mode === "record" ? prepared.recording.path : undefined;
    return this.startRun(
      "run.start",
      // `run.start` is not cancellable at the engine, so its generated call
      // takes no signal: the Channel gives the start up in the Client and
      // tells the engine with `$/cancel`, which it may ignore.
      () => {
        warnDeprecatedSettings(params.settings);
        return this.#runHost.calls.call("run.start", params, callOptions);
      },
      (host, started) => new Run(host, started, false, recordPath),
    );
  }

  /**
   * Starts a Recipe's run, a Run with no handler in the program, and answers
   * once it is started. Its Run ID works as `run.start`'s. With `detached`,
   * the Run outlives the program that started it: closing its value frees
   * only the value, `run.finish` waits for its end and `run.stop` stops it.
   *
   * @experimental
   */
  async startRecipe(recipe: string, options: HandlerlessStartOptions = {}): Promise<Run> {
    warnEntry(collieOperations, "recipe.start");
    const prepared = await prepareRecording(
      options.recording,
      this.#defaultEmptyReplay,
      this.#info?.kind === "remote",
    );
    const recordPath = prepared.recording?.mode === "record" ? prepared.recording.path : undefined;
    const params: RecipeStartParams = {
      recipe,
      ...handlerlessParams(options, this.project(), prepared),
    };
    const callOptions = startCallOptions(options);
    return this.startRun(
      "recipe.start",
      () => {
        warnDeprecatedSettings(params.settings);
        return this.#runHost.calls.call("recipe.start", params, callOptions);
      },
      (host, started) => new Run(host, started, options.detached === true, recordPath),
    );
  }

  /**
   * Starts a code-free catalog run, a Run with no handler in the program
   * whose verbs come from the catalog (ADR 0036): an Extraction of a page by
   * a schema, `extract`, an Agent task, `agent`, or a Plan replayed with no
   * model call, `plan_replay`; and answers once it is started. Its Run ID
   * works as `run.start`'s. With `detached`, the Run outlives the program
   * that started it: closing its value frees only the value, `run.finish`
   * waits for its end and `run.stop` stops it.
   *
   * @experimental
   */
  async startCatalogRun(
    target: CatalogTarget,
    options: HandlerlessStartOptions = {},
  ): Promise<Run> {
    warnEntry(collieOperations, "catalog_run.start");
    const prepared = await prepareRecording(
      options.recording,
      this.#defaultEmptyReplay,
      this.#info?.kind === "remote",
    );
    const recordPath = prepared.recording?.mode === "record" ? prepared.recording.path : undefined;
    const params: CatalogRunStartParams = {
      target,
      ...handlerlessParams(options, this.project(), prepared),
    };
    const callOptions = startCallOptions(options);
    return this.startRun(
      "catalog_run.start",
      () => {
        warnDeprecatedSettings(params.settings);
        return this.#runHost.calls.call("catalog_run.start", params, callOptions);
      },
      (host, started) => new Run(host, started, options.detached === true, recordPath),
    );
  }

  /**
   * Opens a view of the Run `runId` names, one another program started such
   * as a detached Run, with no round trip (ADR 0102). The view takes no
   * writer role, and closing it frees only the view. Fails with `closed`
   * once the Connection is closed.
   */
  async openRun(runId: string): Promise<RunView> {
    this.#openOrThrow("openRun");
    return new RunView(this.#runHost, runId);
  }

  /**
   * Opens a view of a Product's own RunView subclass (such as `CrawlRunView`)
   * with no round trip, failing with `closed` once the Connection is closed.
   */
  async openRunWith<View extends RunView>(
    operation: string,
    make: (host: RunHost) => View,
  ): Promise<View> {
    this.#openOrThrow(operation);
    return make(this.#runHost);
  }

  /**
   * Starts a Run of a Product's own type with `start`, such as a crawl's,
   * and holds the Run `make` builds on the engine's answer, so the
   * Connection's close closes it.
   */
  async startRun<Started extends Run>(
    operation: string,
    start: () => Promise<RunStarted>,
    make: (host: RunHost, started: RunStarted) => Started,
  ): Promise<Started> {
    this.#openOrThrow(operation);
    // The start goes out at once when the level did not change, so a close
    // right after it still finds it in flight and cancels it.
    const told = this.#followLogLevel();
    if (told !== undefined) {
      await told;
      this.#openOrThrow(operation);
    }
    const started = await start();
    this.#logStart(started);
    const run = make(this.#runHost, started);
    this.#runs.add(run);
    return run;
  }

  /**
   * Tells the host's logger how a start with an existing Run ID reached its
   * Run: resumed at info, ended at warning, since the Run then takes no new
   * work (ADR 0102). A new Run is not logged.
   */
  #logStart({ runId, startedAs }: RunStarted): void {
    const fields = { runId, startedAs };
    switch (startedAs) {
      case "new":
        return;
      case "resumed":
        this.#logger?.info(
          `The start resumed the Run \`${runId}\` from its committed state.`,
          fields,
        );
        return;
      case "ended":
        this.#logger?.warn(
          `The start found the Run \`${runId}\` ended: it is returned as it ended and takes no new work.`,
          fields,
        );
        return;
    }
  }

  /**
   * Tells the engine the level the host's logger records now, with
   * `connection.set_log_level`, when it changed since the engine was last
   * told, and answers once the engine answered; nothing is sent and nothing
   * is answered when it did not change, and nothing polls it.
   */
  #followLogLevel(): Promise<void> | undefined {
    const level = logLevelOf(this.#logger);
    if (level === this.#logLevel) {
      return undefined;
    }
    return this.#tellLogLevel(level);
  }

  /**
   * Tells the engine `level`. The engine's logs are telemetry, so a refusal
   * fails no start: it goes to the host's logger at warning, and the level
   * the engine kept stays the one told, so the next Run's start tells it
   * again. A Connection that ended or is closing fails with its own error.
   */
  async #tellLogLevel(level: LogLevel): Promise<void> {
    const before = this.#logLevel;
    this.#logLevel = level;
    try {
      await this.#operations.connectionSetLogLevel({ logLevel: level });
    } catch (error) {
      // A start begun meanwhile may have told the engine a newer level.
      if (this.#logLevel === level) {
        this.#logLevel = before;
      }
      if (this.#ended || this.#closing !== undefined) {
        throw error;
      }
      this.#logger?.warn(
        `The engine refused the log level \`${level}\`; it keeps sending its logs at \`${before}\`.`,
        { logLevel: level, error },
      );
    }
  }

  /**
   * The Connection's calls, typed by a Product's operation table, which
   * send each declared field in the engine's spelling and read each in
   * camelCase, each point in time as a `Date`, by `wire` (ADRs 0092 and
   * 0099).
   */
  caller<Types extends Record<keyof Types, OperationTypes>>(
    wire: Wire<keyof Types & string>,
  ): Caller<Types> {
    const callWithRedirect = (
      operation: string,
      params: unknown,
      options: CallOptions,
    ): Promise<unknown> => this.#callWithRedirect(operation, params, options);
    const traceContext = (): TraceContext | undefined => this.#traceContext();
    return {
      async call<Name extends keyof Types & string>(
        operation: Name,
        params: Types[Name]["params"],
        options: CallOptions,
      ): Promise<Types[Name]["result"]> {
        const sent = carry(toWire(params, wire.params[operation], wire.types), traceContext());
        const result = await callWithRedirect(operation, sent, options);
        // Engine answers are not validated beyond `hello`'s protocol version (STYLE.md): the result is the operation's as the catalog types it.
        return fromWire(result, wire.results[operation], wire.types);
      },
    };
  }

  /**
   * Shows each setting's effective value, the layer that set it and the layer
   * that locked it, from the built-in defaults, the Operator policy, user
   * configuration, the project configuration given and the run layer: the
   * Connection's own settings with the run values given over them, a live Run's
   * as it opened when `run_id` names one, or an open Session's over its Run's
   * and Connection's when `session_id` names one; and lists the keys only the
   * other Product honours as that Product's.
   *
   * What the Connection runs with (ADR 0083): each setting under `keys`,
   * each a key or a prefix of keys such as `timeout`, every one when left
   * out, with the origin that set it too, as `goodfetch config explain`
   * shows them, the project file `connect()` read as the project
   * configuration. Fails with `closed` once the Connection is closed.
   */
  explainSettings(keys?: readonly string[]): Promise<SettingsExplanation> {
    this.#openOrThrow("config.explain");
    const project = this.project();
    return this.#operations.configExplain({
      ...(keys === undefined ? {} : { keys: [...keys] }),
      ...(project === undefined ? {} : { project }),
    });
  }

  /**
   * Converts caller-supplied Base64 bytes (HTML or PDF) offline into text,
   * Markdown, fields, or per-page/layout views with zero network, browser,
   * Run, or persistence.
   *
   * @experimental
   */
  convert(params: ConvertParams, options: CallOptions = {}): Promise<ConvertResult> {
    this.#openOrThrow("document.convert");
    return this.#operations.documentConvert(params, options);
  }

  /**
   * The raw catalog call on the Connection (ADR 0099): sends `operation`,
   * one that acts on no value or whose params name every value, with
   * `params` as the wire's JSON, and answers its result as the engine sent
   * it, both in snake_case. Fails with `closed` once the Connection is.
   */
  call(
    operation: string,
    params: RawParams = {},
    options: RawCallOptions = {},
  ): Promise<JSONValue> {
    return rawCall(
      (name, sent, callOptions) => this.#raw(name, sent, callOptions),
      operation,
      params,
      options,
    );
  }

  /**
   * @internal Sends `operation` as a model-acting tool call on this shared
   * SDK Connection (`acting_for_model: true`, ADR 0092). Used only by
   * Framework adapters through `@goodfetch/collie-client/runtime`.
   */
  callAsModel(
    operation: string,
    params: RawParams = {},
    options: RawCallOptions = {},
  ): Promise<JSONValue> {
    return rawCall(
      (name, sent, callOptions) => this.#raw(name, sent, callOptions),
      operation,
      params,
      options,
      undefined,
      true,
    );
  }

  /**
   * Sends `method`, which the engine answers once it has streamed what the
   * Client granted credits for; `notified` hears each notification.
   */
  stream(method: string, params: unknown, options: ChannelOpenOptions): Stream {
    return this.#open(method, carry(params, this.#traceContext()), options);
  }

  /**
   * @internal Sends a streamed call (such as `run.records`) marked with
   * `form: "tool"` and `acting_for_model: true` (ADR 0092), preserving the
   * model-acting `_meta` envelope across both initial send and `resumable`
   * reconnects.
   */
  openModelStream(
    method: string,
    params: Readonly<Record<string, unknown>>,
    options: ChannelOpenOptions,
  ): Stream {
    const tag = (payload: unknown): unknown => {
      const base = isRecord(payload) ? payload : {};
      const existing = isRecord(base[META]) ? base[META] : {};
      return carry(
        {
          ...base,
          [META]: { ...existing, form: "tool", acting_for_model: true },
        },
        this.#traceContext(),
      );
    };
    const { resume } = options;
    const wrappedOptions: ChannelOpenOptions =
      resume === undefined
        ? options
        : {
            ...options,
            resume: () => {
              const resumed = resume();
              return { ...resumed, params: tag(resumed.params) };
            },
          };
    return this.#open(method, tag(params), wrappedOptions);
  }

  /** The timeout setting `key` resolved by the engine's `hello` result, if any. */
  timeoutSetting(key: string): ErrorLimit | undefined {
    return this.#channel.timeoutSetting(key);
  }

  /** Sends the streamed call `method` with `params` as they are, following `run_moved` once before any item arrives (ADR 0055). */
  #open(method: string, params: unknown, options: ChannelOpenOptions): Stream {
    this.#openOrThrow(method);
    if (method === "events.subscribe") {
      return this.#openEventsSubscribe(isRecord(params) ? params : {}, options);
    }
    const streamSignal =
      options.signal === undefined
        ? this.#closingStreams.signal
        : AbortSignal.any([options.signal, this.#closingStreams.signal]);
    let receivedAny = false;
    const wrappedNotified =
      options.notified === undefined
        ? undefined
        : (noteMethod: string, noteParams: unknown): void => {
            receivedAny = true;
            options.notified?.(noteMethod, noteParams);
          };
    const initial = this.#channel.open(method, params, {
      ...options,
      notified: wrappedNotified,
    });
    let activeChannel: Channel = this.#channel;
    let activeId: MessageId = initial.id;
    let redirecting = false;
    let grantedBeforeRedirect = 0;
    let pendingGrants = 0;
    const pendingNotes: Array<{ readonly method: string; readonly params: unknown }> = [];

    const remapParams = (noteParams: unknown): unknown => {
      if (
        activeChannel !== this.#channel &&
        isRecord(noteParams) &&
        noteParams["id"] === initial.id
      ) {
        return { ...noteParams, id: activeId };
      }
      return noteParams;
    };

    const result = initial.result.catch(async (error: unknown) => {
      if (receivedAny) {
        throw error;
      }
      const advertiseUrl = runMovedAdvertiseUrl(error);
      if (advertiseUrl === undefined) {
        throw error;
      }
      const { clientDeadline } = initial;
      const handshakeBudgetMs =
        clientDeadline === undefined
          ? undefined
          : this.#remainingClientBudget(method, clientDeadline);
      redirecting = true;
      let redirected: RedirectedEventsChannel;
      try {
        redirected = await this.#openRedirectChannel(
          advertiseUrl,
          { signal: streamSignal, deadline: options.deadline },
          error,
          handshakeBudgetMs,
          clientDeadline?.limit,
        );
      } catch (redirectError) {
        redirecting = false;
        throw redirectError;
      }
      try {
        let redirectOptions: ChannelOpenOptions = { ...options, signal: streamSignal };
        if (clientDeadline !== undefined && options.deadline !== undefined) {
          const remainingAfter = this.#remainingClientBudget(method, clientDeadline);
          redirectOptions = {
            ...redirectOptions,
            deadline: { ...options.deadline, value: remainingAfter },
          };
        }
        const next = redirected.channel.open(method, params, redirectOptions);
        activeChannel = redirected.channel;
        activeId = next.id;
        redirecting = false;
        const totalCredits = grantedBeforeRedirect + pendingGrants;
        pendingGrants = 0;
        if (totalCredits > 0) {
          redirected.channel.notify("$/credit", { id: next.id, credits: totalCredits });
        }
        for (const note of pendingNotes.splice(0)) {
          redirected.channel.notify(note.method, remapParams(note.params));
        }
        return await next.result;
      } finally {
        redirecting = false;
        await redirected.close();
      }
    });

    return {
      id: initial.id,
      result,
      grant: (credits) => {
        if (redirecting) {
          pendingGrants += credits;
          return;
        }
        if (!receivedAny && activeChannel === this.#channel) {
          grantedBeforeRedirect += credits;
        }
        activeChannel.notify("$/credit", { id: activeId, credits });
      },
      notify: (noteMethod, noteParams) => {
        if (redirecting) {
          pendingNotes.push({ method: noteMethod, params: noteParams });
          return;
        }
        activeChannel.notify(noteMethod, remapParams(noteParams));
      },
    };
  }

  /** Serves the engine's requests of `method` with `served`; a method none serves is answered `-32601`. */
  serve(method: string, served: Served): void {
    this.#served.set(method, served);
  }

  /**
   * Closes the Connection; idempotent. It closes each Run it opened first,
   * stopping one still running, cancels the calls in flight, then ends its
   * Attached engine and waits for it to stop.
   */
  close(): Promise<void> {
    this.#closing ??= this.#close();
    return this.#closing;
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }

  /** Sends `operation` as the main path does, its params and result unconverted. */
  #raw(operation: string, params: unknown, options: CallOptions): Promise<unknown> {
    this.#openOrThrow(operation);
    return this.#callWithRedirect(operation, carry(params, this.#traceContext()), options);
  }

  /** Sends `operation` and follows a `run_moved` redirect once (ADR 0055). */
  async #callWithRedirect(
    operation: string,
    carried: unknown,
    options: CallOptions,
  ): Promise<unknown> {
    const outcome = await this.#channel.callOutcome(operation, carried, options);
    if (outcome.ok) {
      return outcome.value;
    }
    const advertiseUrl = runMovedAdvertiseUrl(outcome.error);
    if (advertiseUrl === undefined) {
      throw outcome.error;
    }
    return await this.#followRunMoved(
      advertiseUrl,
      operation,
      carried,
      options,
      outcome.firstDispatchedTimeoutMs,
      outcome.clientDeadline,
      outcome.error,
    );
  }

  /**
   * Opens a temporary WebSocket channel to `advertiseUrl`, completes `hello`
   * bounded by the tighter of `timeout.connect` and the call's budget
   * (reduced `firstDispatchedTimeoutMs`, remaining Client-kept budget, or
   * explicit deadline), and checks `speaks()` on the redirected `hello` reply
   * (ADR 0038, ADR 0055).
   */
  async #openRedirectChannel(
    advertiseUrl: string,
    options: CallOptions,
    originalError: unknown,
    callBudgetMs?: number,
    callLimit?: ErrorLimit,
  ): Promise<RedirectedEventsChannel> {
    const target = normalizeRedirectUrl(advertiseUrl);
    if (target === undefined) {
      throw originalError;
    }
    const connect = connectLimit(this.#options.timeout, this.#options.project);
    const callMs =
      callBudgetMs ??
      (typeof options.deadline?.value === "number" ? options.deadline.value : undefined);
    let boundMs: number | undefined = connect?.value;
    if (callMs !== undefined && (boundMs === undefined || callMs < boundMs)) {
      boundMs = callMs;
    }
    const startedAt = Date.now();
    const timeoutController = boundMs === undefined ? undefined : new AbortController();
    let timedOut = false;
    const timer =
      boundMs === undefined || timeoutController === undefined
        ? undefined
        : setTimeout(() => {
            timedOut = true;
            timeoutController.abort();
          }, boundMs);
    const handshakeSignal =
      options.signal !== undefined && timeoutController !== undefined
        ? AbortSignal.any([options.signal, timeoutController.signal])
        : (options.signal ?? timeoutController?.signal);

    const exceeded = (): Error => {
      const limit: ErrorLimit =
        connect !== null && boundMs === connect.value
          ? connect.limit
          : (callLimit ?? {
              key: options.deadline?.key ?? TIMEOUT_CONNECT,
              value: boundMs ?? 0,
              layer: "run",
              origin: "argument",
            });
      return phaseExceeded(
        `${limit.key} (${boundMs ?? 0} ms) passed before the Group member at ${advertiseUrl} completed the redirected handshake`,
        `Raise connect()'s timeout, or check why the target Group member at ${advertiseUrl} did not answer.`,
        limit,
        startedAt,
        "hello",
      );
    };

    try {
      const transport = await openWebSocket(target.wsUrl, {
        origin: target.origin,
        signal: handshakeSignal,
      });
      if (timedOut) {
        throw exceeded();
      }
      if (transport === undefined) {
        throw new DaemonUnreachableError(
          `No Group member at ${advertiseUrl} opened a WebSocket of subprotocol ${WEBSOCKET_SUBPROTOCOL}`,
          {
            fix: "Check that the target Group member is running and reachable at its advertise_url.",
          },
        );
      }
      const { errorClasses, operationNames, bounds } = this.#options;
      let transportEnded = false;
      const channel = new Channel(
        transport,
        {
          ended: async () => {
            transportEnded = true;
            return new ClosedError(
              runtimeMessage("the redirected Group member closed the connection", {
                fix: CONNECT_AGAIN,
              }),
              { fix: CONNECT_AGAIN },
            );
          },
          failure: (error) => errorOfReply(error, errorClasses),
          operationNames,
          serve: (method, reqParams, signal) => this.#served.get(method)?.(reqParams, signal),
          notified: (method, reqParams) => {
            if (method === LOG) {
              logEngineEvent(this.#logger, reqParams);
            }
          },
        },
        bounds,
      );
      let engineInstance: string | undefined;
      try {
        const answer = await channel.call("hello", this.#helloParams(this.#options), {
          signal: handshakeSignal,
        });
        this.#assertProtocolVersion(answer);
        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- the one answer checked is the protocol version it speaks, above (STYLE.md).
        const greeted = fromWire(
          answer,
          { type: "HelloResult" satisfies CollieWireType },
          collieWire.types,
        ) as HelloResult;
        channel.capCallsInFlight(greeted.maxCallsInFlight ?? Number.POSITIVE_INFINITY);
        channel.boundByTimeoutSettings(greeted.timeouts ?? []);
        engineInstance =
          typeof greeted.engineInstance === "string" ? greeted.engineInstance : undefined;
      } catch (error) {
        await channel.close();
        if (timedOut) {
          throw exceeded();
        }
        throw error;
      }
      return {
        channel,
        engineInstance,
        transportEnded: () => transportEnded,
        close: () => channel.close(),
      };
    } catch (error) {
      if (timedOut) {
        throw exceeded();
      }
      throw error;
    } finally {
      if (timer !== undefined) {
        clearTimeout(timer);
      }
    }
  }

  /**
   * Follows a `run_moved` redirect to the named Group member's `advertise_url`
   * once (ADR 0038, ADR 0055). For engine-kept explicit timeouts, sends any
   * reduced `firstDispatchedTimeoutMs` untouched as wire `params["timeout"]`
   * without subtracting redirect RTT or handshake duration; for Client-kept
   * deadlines (`rewriteTimeoutParam: false`, e.g. `dispatchTimeout`), fails
   * closed when expired and carries remaining wall budget (1 ms floor) across
   * handshake and redirected call without mutating wire `params["timeout"]`.
   */
  async #followRunMoved(
    advertiseUrl: string,
    operation: string,
    params: unknown,
    options: CallOptions,
    firstDispatchedTimeoutMs: number | undefined,
    clientDeadline: ClientDeadline | undefined,
    originalError: unknown,
  ): Promise<unknown> {
    const deadline = options.deadline;
    const handshakeBudgetMs =
      clientDeadline !== undefined
        ? this.#remainingClientBudget(operation, clientDeadline)
        : firstDispatchedTimeoutMs;
    const redirected = await this.#openRedirectChannel(
      advertiseUrl,
      options,
      originalError,
      handshakeBudgetMs,
      clientDeadline?.limit,
    );
    let redirectParams = params;
    let redirectOptions: CallOptions = options;
    if (clientDeadline !== undefined && deadline !== undefined) {
      let remainingAfter: number;
      try {
        remainingAfter = this.#remainingClientBudget(operation, clientDeadline);
      } catch (budgetError) {
        await redirected.close();
        throw budgetError;
      }
      redirectOptions = {
        ...options,
        deadline: { ...deadline, value: remainingAfter },
      };
    } else {
      if (firstDispatchedTimeoutMs !== undefined && isRecord(params)) {
        redirectParams = { ...params, timeout: firstDispatchedTimeoutMs };
      }
      if (firstDispatchedTimeoutMs !== undefined && deadline !== undefined) {
        redirectOptions = {
          ...options,
          deadline: { ...deadline, value: firstDispatchedTimeoutMs },
        };
      }
    }
    try {
      return await redirected.channel.call(operation, redirectParams, redirectOptions);
    } finally {
      await redirected.close();
    }
  }

  #remainingClientBudget(operation: string, deadline: ClientDeadline): number {
    const remaining = deadline.expiresAt - Date.now();
    if (remaining <= 0) {
      throw this.#clientDeadlineExceeded(operation, deadline);
    }
    return Math.max(1, Math.ceil(remaining));
  }

  #clientDeadlineExceeded(
    operation: string,
    { limit, expiresAt }: ClientDeadline,
  ): DeadlineExceededError {
    return new DeadlineExceededError(
      `the call waited ${limit.value} ms after dispatch without an answer`,
      {
        code: "deadline_exceeded",
        group: "deadline_exceeded",
        retryable: true,
        operation,
        fix: "Inspect the Run through authorized reads before trying again.",
        limit,
        details: { elapsed: Math.max(0, Date.now() - (expiresAt - limit.value)) },
      },
    );
  }

  #openOrThrow(operation: string): void {
    if (this.#closing !== undefined) {
      throw new ClosedError(
        runtimeMessage(CLOSED, {
          operation: spelledOperation(this.#operationNames, operation),
          fix: CONNECT_AGAIN,
        }),
        { operation, fix: CONNECT_AGAIN },
      );
    }
  }

  /**
   * Sets each of `limits` on this Client connection's own scope, one
   * `usage.set` each, in order (ADR 0080's note of issue 2830).
   */
  async #setLimits(limits: readonly RunLimit[], signal: AbortSignal | undefined): Promise<void> {
    for (const limit of limits) {
      await this.#channel.call("usage.set", usageSetParams(limit), { signal });
    }
  }

  async #hello(options: ClientConnectionOptions): Promise<void> {
    const { daemon, signal, connectStartedAt } = options;
    let answer: unknown;
    try {
      answer = await this.#answerWithin(
        this.#channel.call("hello", this.#helloParams(options), { signal }),
        connectLimit(options.timeout, options.project),
        connectStartedAt ?? Date.now(),
      );
    } catch (error) {
      throw daemon !== undefined &&
        (error instanceof EngineExitedError || error instanceof ClosedError)
        ? daemon.closedAtHello()
        : error;
    }
    this.#greeted(answer);
  }

  /** `hello`'s params in the wire's form, naming the log level the engine was last told. */
  #helloParams(options: ClientConnectionOptions): unknown {
    const { needs, daemon, settings, handlerSpecs, extraHandlers } = options;
    const handlers = declaredHandlers(options, handlerSpecs, extraHandlers);
    const params: HelloParams = {
      protocolVersion: PROTOCOL_VERSION,
      surface: "sdk_typescript",
      form: "typescript",
      needs,
      productVersion: PRODUCT_VERSION,
      logLevel: this.#logLevel,
      ...(daemon === undefined ? {} : { token: daemon.token }),
      ...(settings === undefined ? {} : { settings }),
      ...(handlers === undefined ? {} : { handlers }),
    };
    return toWire(params, { type: "HelloParams" satisfies CollieWireType }, collieWire.types);
  }

  /**
   * Checks that `answer` names a protocol version this Client speaks, without
   * mutating Connection state.
   *
   * @throws {ProtocolVersionUnsupportedError} when the engine speaks no
   * protocol version this Client takes.
   */
  #assertProtocolVersion(answer: unknown): void {
    const spoken = protocolVersionOf(answer);
    if (spoken === undefined || !speaks(spoken)) {
      throw new ProtocolVersionUnsupportedError(
        spoken === undefined
          ? `this Client speaks protocol ${PROTOCOL_VERSION}, and the engine's answer names no protocol version`
          : `this Client speaks protocol ${PROTOCOL_VERSION}, and the engine answered with ${spoken}`,
        {
          fix:
            spoken === undefined
              ? `Use the engine and the SDK of one Product version: this SDK ${PRODUCT_VERSION} speaks protocol ${PROTOCOL_VERSION}.`
              : `Use the engine and the SDK of one Product version: this SDK ${PRODUCT_VERSION} speaks protocol ${PROTOCOL_VERSION}, and the engine ${productVersionOf(answer)} speaks ${spoken}.`,
          details: {
            client_protocol_version: PROTOCOL_VERSION,
            engine_protocol_version: spoken ?? null,
          },
        },
      );
    }
  }

  /**
   * Takes `hello`'s answer: the engine it reached, and its cap of calls.
   *
   * @throws {ProtocolVersionUnsupportedError} when the engine speaks no
   * protocol version this Client takes.
   */
  #greeted(answer: unknown): void {
    this.#assertProtocolVersion(answer);
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- the one answer checked is the protocol version it speaks, above (STYLE.md).
    const result = fromWire(
      answer,
      { type: "HelloResult" satisfies CollieWireType },
      collieWire.types,
    ) as HelloResult;
    // The engine refuses a call past its cap with `too_many_calls`: the
    // Channel queues the rest under it, and a greeting that omits the cap
    // clears any earlier cap (ADR 0038; issue 2529).
    this.#channel.capCallsInFlight(result.maxCallsInFlight ?? Number.POSITIVE_INFINITY);
    // A call queued under that cap with no timeout of its own waits no
    // longer than its setting's value (ADR 0038; issue 3193).
    this.#channel.boundByTimeoutSettings(result.timeouts ?? []);
    this.#engineInstance = result.engineInstance;
    if (result.privateEndpoint !== undefined && result.privateEndpoint !== null) {
      this.#workerTarget = {
        kind: "private",
        address: result.privateEndpoint.address,
        tokenFile: result.privateEndpoint.tokenFile,
      };
    }
    this.#info = {
      kind: this.#reached.kind,
      product: result.product,
      version: result.productVersion,
      protocolVersion: result.protocolVersion,
      projectFile: this.#project?.carried.path ?? null,
      home: this.#reached.home,
      enginePath: this.#engine?.path ?? null,
      url: this.#reached.url,
      fallback: this.#reached.fallback ?? null,
    };
  }

  /**
   * `hello`'s answer, once `called` gives it within `connect`, its
   * `timeout.connect` (ADR 0083), counted from `startedAt`.
   *
   * @throws {DeadlineExceededError} past it, its `limit` naming
   * `timeout.connect` and the layer that set it, and `waited_for` `hello`.
   */
  async #answerWithin(
    called: Promise<unknown>,
    connect: ConnectLimit | null,
    startedAt: number,
  ): Promise<unknown> {
    if (connect === null) {
      return called;
    }
    const { value, limit } = connect;
    const answer = await within(called, Math.max(0, startedAt + value - Date.now()));
    if (answer !== TIMED_OUT) {
      return answer;
    }
    throw phaseExceeded(
      `${TIMEOUT_CONNECT} (${value} ms) passed before the engine answered hello`,
      "Raise connect()'s timeout, or find why the engine does not answer in the engine's stderr, which the logger got.",
      limit,
      startedAt,
      "hello",
    );
  }

  /**
   * Closes the Runs, cancels the calls in flight and ends the engine, all
   * within `timeout.close`. Past it, whatever is still waiting is cancelled,
   * an Attached engine is killed, and the close fails with
   * `deadline_exceeded`.
   */
  async #close(): Promise<void> {
    const startedAt = Date.now();
    const closed = await within(this.#closeInOrder(), CLOSE_TIMEOUT);
    if (closed === TIMED_OUT) {
      this.#closingStreams.abort(cancelledByClose());
      this.#channel.cancelAll(cancelledByClose());
      this.#engine?.kill();
      this.#closingLink.abort();
      await this.#channel.close();
      await this.#engine?.exited;
      throw phaseExceeded(
        `the Connection did not close within timeout.close (${CLOSE_TIMEOUT} ms), so its engine was stopped`,
        "Raise timeout.close, or find why the engine stopped answering in the engine's stderr, which the logger got.",
        { key: "timeout.close", value: CLOSE_TIMEOUT, layer: "default" },
        startedAt,
        "close",
      );
    }
    if (closed.failure !== undefined) {
      throw closed.failure;
    }
  }

  /** Closes each Run, then cancels the calls in flight and ends the engine; answers the first Run's failure. */
  async #closeInOrder(): Promise<{ readonly failure: unknown }> {
    let failure: unknown;
    for (const run of this.#runs) {
      try {
        await run.close();
      } catch (error) {
        failure ??= error;
      }
    }
    this.#closingStreams.abort(cancelledByClose());
    this.#channel.cancelAll(cancelledByClose());
    // The link this close ends is not reached again; a Run closed above
    // waited for a link that had dropped to be reached again.
    this.#closingLink.abort();
    await this.#channel.close();
    // An Attached engine stops at the end of its input.
    await this.#engine?.exited;
    await this.#channel.ended;
    return { failure };
  }

  /**
   * Ends a Connection that never opened: both sides at once, since nothing
   * it still holds to write or to read matters, then waits for the engine,
   * which stops at the end of its input, to be gone.
   */
  async #end(): Promise<void> {
    this.#channel.abandon();
    if (this.#engine !== undefined) {
      await this.#engine.stop(CLOSE_TIMEOUT);
    }
    await this.#channel.ended;
  }

  async #endedWith(end: TransportEnd): Promise<GoodfetchError> {
    this.#ended = true;
    if (end.kind === "invalid") {
      this.#engine?.kill();
      return new EngineOutputInvalidError(
        "the engine wrote a line that is not one JSON-RPC message, so the Connection ended",
        { details: { line: end.line } },
      );
    }
    // Each call it fails gets a copy headed by its operation (`inCall`).
    if (this.#closing !== undefined) {
      return new ClosedError(runtimeMessage(CLOSED, { fix: CONNECT_AGAIN }), {
        fix: CONNECT_AGAIN,
      });
    }
    // A Daemon, this machine's or a remote one, outlives the Connection it
    // drops: the Connection is closed, not its engine ended (as in Rust).
    if (this.#reached.kind !== "attached") {
      return new ClosedError(runtimeMessage(DROPPED, { fix: CONNECT_AGAIN }), {
        fix: CONNECT_AGAIN,
        cause: end.kind === "ended" ? undefined : end.cause,
      });
    }
    const exit = await this.#exitOfEngine();
    return new EngineExitedError(
      exit.exitCode === null && exit.signal === null
        ? "the engine ended before its Connection was closed"
        : `the engine ended before its Connection was closed, with ${exit.signal ?? `exit code ${exit.exitCode}`}`,
      {
        details: { exit_code: exit.exitCode, signal: exit.signal, stderr_tail: exit.stderrTail },
        cause: end.kind === "ended" ? undefined : end.cause,
      },
    );
  }

  async #exitOfEngine(): Promise<EngineExit> {
    const unknown: EngineExit = { exitCode: null, signal: null, stderrTail: "" };
    if (this.#engine === undefined) {
      return unknown;
    }
    const exit = await within(this.#engine.exited, EXIT_GRACE);
    return exit === TIMED_OUT ? unknown : exit;
  }
}

/** How long opening a Connection waits for `hello`'s answer, and the setting that says so. */
interface ConnectLimit {
  readonly value: number;
  readonly limit: ErrorLimit;
}

/**
 * The `timeout.connect` limit of a `connect()` whose `timeout` is
 * `timeout`, already checked by `timeoutOf`, and which read `project`: at
 * the run layer, given as an argument; when left out, the project file's,
 * or its 30 s default; `null` for none.
 */
export function connectLimit(
  timeout: number | null | undefined,
  project: ProjectFile | undefined,
): ConnectLimit | null {
  const key = TIMEOUT_CONNECT;
  if (timeout === null) {
    return null;
  }
  if (timeout !== undefined) {
    return { value: timeout, limit: { key, value: timeout, layer: "run", origin: "argument" } };
  }
  const value = project?.connectTimeout;
  return value === undefined
    ? { value: CONNECT_TIMEOUT, limit: { key, value: CONNECT_TIMEOUT, layer: "default" } }
    : { value, limit: { key, value, layer: "project_configuration" } };
}

/**
 * The error a call in flight fails with when its program closes its
 * Connection: cancelled by the program, its Connection closed under it
 * (ADRs 0078 and 0113). A call made once it is closed fails with `closed`.
 */
function cancelledByClose(): CallCancelledError {
  return new CallCancelledError("the call's Connection was closed", {
    details: { by: "program", closed: "connection" },
  });
}

export interface PreparedRecording {
  readonly recording?: Recording | undefined;
  readonly recordingBytes?: string | undefined;
}

/**
 * Prepares the Response recording input for a Run's start (ADR 0105, #4868):
 * - `replay`: reads the WARC file on the program's machine and sends Base64 bytes.
 * - `strict_replay`: local engines read the resolved local path directly without
 *   IPC transfer; remote Daemons refuse with `replay_not_allowed` unless
 *   `allowRemoteTransfer: true` is explicitly set.
 * - omitted on a `TestEngine`: replays an empty recording.
 */
async function prepareRecording(
  recording: Recording | undefined,
  defaultEmptyReplay: boolean,
  isRemote: boolean,
): Promise<PreparedRecording> {
  if (recording === undefined) {
    return defaultEmptyReplay
      ? { recording: { mode: "replay", path: "" }, recordingBytes: "" }
      : {};
  }
  if (recording.mode === "strict_replay") {
    if (isRemote) {
      if (recording.allowRemoteTransfer !== true) {
        throw markLocalValidation(
          new ReplayNotAllowedError(
            "Strict replay refuses transferring a local Response recording to a remote engine unless `allowRemoteTransfer: true` is explicitly set.",
            {
              details: {
                reason: "remote_transfer_not_allowed",
                service: "remote_engine",
                fix: "Run strict replay locally, or set `allowRemoteTransfer: true` on `recording` to explicitly transfer the archive.",
              },
            },
          ),
        );
      }
      return readRecordingBytes(recording);
    }
    const resolved =
      recording.path.length > 0 && !isAbsolute(recording.path)
        ? { ...recording, path: resolvePath(recording.path) }
        : recording;
    return { recording: resolved };
  }
  if (recording.mode !== "replay") {
    return { recording };
  }
  return readRecordingBytes(recording);
}

async function readRecordingBytes(recording: Recording): Promise<PreparedRecording> {
  try {
    const bytes = await readFile(recording.path);
    return { recording, recordingBytes: bytes.toString("base64") };
  } catch (error) {
    const reason = error instanceof Error ? error.message : String(error);
    throw markLocalValidation(
      new RecordingInvalidError(
        `Could not read the Response recording \`${recording.path}\`: ${reason}`,
        {
          details: { recording: recording.path, reason },
          fix: "Record the file again, or name another.",
          cause: error,
        },
      ),
    );
  }
}

/**
 * The params every start carries, from `options` and the project file
 * `connect()` read; a `timeout` off its form fails with `setting_invalid`
 * before anything is sent.
 */
function commonParams(
  options: CommonStartOptions,
  project: ProjectSettings | undefined,
  prepared: PreparedRecording,
): Omit<RecipeStartParams, "recipe" | "detached"> {
  const limits = limitList(options.limits);
  const settings = settingsOnWire(options.settings);
  const timeout = timeoutOf(options.timeout, "timeout.run");
  return {
    ...(options.runId === undefined ? {} : { runId: options.runId }),
    ...(options.tags === undefined ? {} : { tags: [...options.tags] }),
    ...(limits.length === 0 ? {} : { limits }),
    ...(settings === undefined ? {} : { settings }),
    ...(project === undefined ? {} : { project }),
    ...(prepared.recording === undefined ? {} : { recording: prepared.recording }),
    ...(prepared.recordingBytes === undefined ? {} : { recordingBytes: prepared.recordingBytes }),
    ...(timeout === undefined ? {} : { timeout }),
    ...(options.groupMember === undefined ? {} : { groupMember: options.groupMember }),
  };
}

/** Builds `CallOptions` for a start RPC call, checking `dispatchTimeout` up front. */
export function startCallOptions(options: {
  readonly signal?: AbortSignal | undefined;
  readonly resend?: boolean | undefined;
  readonly dispatchTimeout?: number | undefined;
  readonly onDispatch?: (() => void) | undefined;
}): CallOptions {
  const dispatchTimeout =
    options.dispatchTimeout === undefined
      ? undefined
      : timeoutOf(options.dispatchTimeout, "timeout.run");
  return {
    ...(options.signal === undefined ? {} : { signal: options.signal }),
    ...(options.resend === undefined ? {} : { resend: options.resend }),
    ...(options.onDispatch === undefined ? {} : { onDispatch: options.onDispatch }),
    ...(dispatchTimeout === undefined
      ? {}
      : { deadline: { key: "timeout.run", value: dispatchTimeout, rewriteTimeoutParam: false } }),
  };
}

/** The params of `run.start`, from `options` and the project file `connect()` read. */
function startParams(
  options: StartOptions,
  project: ProjectSettings | undefined,
  prepared: PreparedRecording,
): RunStartParams {
  return {
    ...commonParams(options, project, prepared),
    ...(options.plan === undefined ? {} : { plan: options.plan }),
    ...(options.acceptPluginChange === undefined || options.acceptPluginChange.length === 0
      ? {}
      : { acceptPluginChange: [...options.acceptPluginChange] }),
  };
}

/** The params a handler-less start carries besides its target, from `options`. */
function handlerlessParams(
  options: HandlerlessStartOptions,
  project: ProjectSettings | undefined,
  prepared: PreparedRecording,
): Omit<RecipeStartParams, "recipe"> {
  return {
    ...commonParams(options, project, prepared),
    ...(options.detached === true ? { detached: true } : {}),
  };
}

/** The `usage.set` params, in the wire's form, setting `limit` on the Client connection's own scope (ADR 0080's note of issue 2830). */
function usageSetParams(limit: RunLimit): unknown {
  const params: UsageSetParams = { scope: "connection", ...limit };
  return toWire(params, collieWire.params["usage.set"], collieWire.types);
}

/** The protocol version a `hello` answer names, when it names one. */
function protocolVersionOf(answer: unknown): string | undefined {
  const version: unknown =
    typeof answer === "object" && answer !== null && "protocol_version" in answer
      ? answer.protocol_version
      : undefined;
  return typeof version === "string" ? version : undefined;
}

/** The Product version a `hello` answer names, for a message. */
function productVersionOf(answer: unknown): string {
  const version: unknown =
    typeof answer === "object" && answer !== null && "product_version" in answer
      ? answer.product_version
      : undefined;
  return typeof version === "string" ? version : "of an unknown version";
}

/**
 * Whether an engine of `version` takes this Client: the same line, at the
 * same or a newer minor (ADR 0030). During `0.y` previews each `0.y` minor
 * is a line of its own, as `goodfetch-protocol`'s rule reads a `hello`.
 */
function speaks(version: string): boolean {
  const [major, minor] = version.split(".").map(Number);
  const [ownMajor, ownMinor] = PROTOCOL_VERSION.split(".").map(Number);
  if (major === undefined || minor === undefined || ownMinor === undefined) {
    return false;
  }
  if (major === 0) {
    return ownMajor === 0 && minor === ownMinor;
  }
  return major === ownMajor && minor >= ownMinor;
}

/**
 * Extracts `advertise_url` from a `run_moved` error's details, when present
 * and non-empty (ADR 0055).
 */
function runMovedAdvertiseUrl(error: unknown): string | undefined {
  if (!(error instanceof GoodfetchError) || error.code !== "run_moved") {
    return undefined;
  }
  const details = error.details;
  if (typeof details !== "object" || details === null) {
    return undefined;
  }
  const url =
    "advertise_url" in details
      ? details.advertise_url
      : "advertiseUrl" in details
        ? details.advertiseUrl
        : undefined;
  return typeof url === "string" && url.length > 0 ? url : undefined;
}

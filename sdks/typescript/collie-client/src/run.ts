// A Run, always opened by its program (ADRs 0078 and 0102). Its members are
// the catalog's, generated (ADR 0099): `finish()` ends it and answers its Run
// report. Hand-written here is what no catalog entry gives: its ID and how it
// started, read without a call, its Key-value store, and `close()`, which
// frees the value and, while the Run is still running, stops it as an abort
// by its Client, resumable by its Run ID, unless the Run was started
// `detached` and outlives its program. Any other call on a closed Run
// fails with `closed`. A Product's package also builds, with `pageOf`, the
// page the engine lends a handler of the Run for one attempt, with
// `attemptStoreOf` the Run's Key-value store bound to that attempt, and fails
// its own Run type's calls on a closed Run with `ensureRunOpen`. A listener a
// program registers on a value (ADR 0081) that throws is removed, and its
// failure waits in the Run for the next call on that value, or the `close()`
// that closes it, to raise `listener_failed`; a value released first logs it.
import { basename } from "node:path";
import {
  startBorrow,
  type ActiveBorrow,
  type BorrowOptions,
  type BorrowableBrowser,
  type BorrowablePage,
} from "./borrow.ts";
import type { CallOptions, Caller, OperationTypes } from "./caller.ts";
import type { ClientConnection, Stream } from "./client-connection.ts";
import { saveFile } from "./file-saving.ts";
import { runEffect, type Effect, type EffectOptions, type EffectResult } from "./effect.ts";
import {
  CallCancelledError,
  ClosedError,
  ListenerFailedError,
  Run as RunMembers,
  collieOperations,
  type CollieOperationTypes,
  type KeyValueStoreAttempt,
  type PageAttempt,
  type PageId,
  type PageResponse,
  type RecordingSaved,
  type RunProgress,
  type RunStarted,
  type SessionId,
  type SettingsExplanation,
} from "./generated/index.ts";
import { FOLLOWED_VALUE, followed } from "./followed.ts";
import { Page, Session } from "./generated/handles.ts";
import { Response } from "./response.ts";
import {
  isGoodfetchError,
  runtimeMessage,
  spelledOperation,
  type OperationNames,
} from "./goodfetch-error.ts";
import { collieWire } from "./generated/wire.ts";
import type { HandleHost, Listener, Opens, Subscription } from "./handle.ts";
import { KeyValueStore, keyValueStoreHost } from "./key-value-store.ts";
import { subscribe, subscribePublished, type Listening } from "./listeners.ts";
import type { Logger } from "./logger.ts";
import { Opened } from "./opened.ts";
import type { RawSend } from "./raw-call.ts";
import { warnEntry } from "./markers.ts";
import { holdInRealm } from "./realm.ts";
import type { ChannelOpenOptions } from "./rpc.ts";
import { Sequence } from "./sequence.ts";
import type { SharedSubscription } from "./shared-subscription.ts";
import { fromWire, toWire, type WirePath } from "./wire.ts";

/** What a Run reaches its engine through: its Connection. */
export interface RunHost {
  /** The Connection the Run runs on, for `saveFile` and chunked streams. */
  readonly connection: ClientConnection;
  /** The Connection's calls. */
  readonly calls: Caller<CollieOperationTypes>;
  /** The Connection's raw calls (ADR 0099), whose params and results it leaves as sent. */
  readonly raw: RawSend;
  /** Whether the Connection can still reach the engine. */
  reachable(): boolean;
  /** Sends a call the engine streams to, such as a listener's `on`. */
  stream(method: string, params: unknown, options: ChannelOpenOptions): Stream;
  /** The Connection's own Subscription, which its listeners of published events share. */
  readonly published: SharedSubscription;
  /** Forgets a closed Run. */
  forget(run: Run): void;
  /** Each operation's name in TypeScript form, which heads a call's `closed` (ADR 0079). */
  readonly operationNames: OperationNames;
  /** The host's logger, which gets a failed listener its value never raised. */
  readonly logger: Logger | undefined;
}

/** What the handles of a Run reach the engine through: its host's connection, calls, streams, Subscription and logger. */
type HandlesHost = Pick<
  RunHost,
  "connection" | "calls" | "raw" | "stream" | "published" | "logger"
>;

/** A listener that threw, which `listener_failed` has not yet raised. */
interface ListenerFailure {
  /** The value it listened to. */
  readonly value: ValueScope | undefined;
  readonly error: ListenerFailedError;
}

/** What a Run and the calls made through it share: its ID, the operations' names its `closed` is headed with, where it stands, and its listeners that failed. */
interface RunScope {
  readonly id: string;
  /** Each operation's name in TypeScript form, which heads a call's `closed`. */
  readonly operationNames: OperationNames;
  state: "running" | "ended" | "closed";
  readonly failures: ListenerFailure[];
  /** Optional Daemon/remote recording save hook invoked when `run.finish`/`stop`/`abort` ends the Run. */
  saveRecordingOnEnd?: ((signal: AbortSignal | undefined) => Promise<void>) | undefined;
}

/** A value a program holds under a Run: a Session, a page, or a Locator built on one. */
interface ValueScope {
  /** The value that opened or built it, when the Run did not. */
  readonly parent: ValueScope | undefined;
  /** Whether its program closed it. */
  closed: boolean;
  /** Its `close` in flight. */
  closing: Promise<void> | undefined;
  /** Whether its handle is watched for release, which a listener on it asks for. */
  watched: boolean;
  /** Whether its program released its handle: a listener of it that throws then is logged at once. */
  released: boolean;
}

/** A value a Run, or `parent`, opens or builds. */
function valueIn(parent: ValueScope | undefined): ValueScope {
  return { parent, closed: false, closing: undefined, watched: false, released: false };
}

/** The `closed` a call `operation` fails with, in ADR 0079's layout. */
function closedIn(
  scope: RunScope,
  operation: string,
  whatFailed: string,
  fix: string,
): ClosedError {
  return new ClosedError(
    runtimeMessage(whatFailed, {
      operation: spelledOperation(scope.operationNames, operation),
      fix,
    }),
    { operation, fix },
  );
}

function ensureOpen(scope: RunScope, operation: string): void {
  if (scope.state === "closed") {
    throw closedIn(
      scope,
      operation,
      `the Run ${scope.id} is closed`,
      "Start the Run again by its Run ID to reach it.",
    );
  }
}

/** Whether `value`, or a value that opened or built it, is closed. */
function isClosed(value: ValueScope | undefined): boolean {
  for (let held = value; held !== undefined; held = held.parent) {
    if (held.closed) return true;
  }
  return false;
}

/** Whether `value` is `within`, or a value `within` opened or built. */
function isWithin(value: ValueScope | undefined, within: ValueScope | undefined): boolean {
  if (within === undefined) return true;
  for (let held = value; held !== undefined; held = held.parent) {
    if (held === within) return true;
  }
  return false;
}

/** Takes from `run` the failed listeners `which` picks. */
function takeFailures(
  run: RunScope,
  which: (failure: ListenerFailure) => boolean,
): ListenerFailedError[] {
  const taken = run.failures.filter(which);
  const kept = run.failures.filter((failure) => !which(failure));
  run.failures.splice(0, run.failures.length, ...kept);
  return taken.map((failure) => failure.error);
}

/** Logs `message` at error level; a logger that throws loses it, since the SDK has nowhere else to say so. */
function logError(
  logger: Logger | undefined,
  message: string,
  fields: Record<string, unknown>,
): void {
  try {
    logger?.error(message, fields);
  } catch {
    // Nowhere else to say it.
  }
}

/** Logs each of `errors` at error level. */
function logFailures(logger: Logger | undefined, errors: readonly ListenerFailedError[]): void {
  for (const error of errors) {
    logError(logger, error.message, {
      code: error.code,
      details: error.details,
      cause: error.cause,
    });
  }
}

/**
 * Raises the first failed listener of `value` or of a value it opened or
 * built, once `value` is closed (ADR 0081), and logs the others, which no
 * later call on a closed value could raise.
 */
function raiseFailuresWithin(
  run: RunScope,
  value: ValueScope | undefined,
  logger: Logger | undefined,
): void {
  const [first, ...rest] = takeFailures(run, (failure) => isWithin(failure.value, value));
  logFailures(logger, rest);
  if (first !== undefined) {
    throw first;
  }
}

/** Logs a failed listener of `value` that nothing raised, once its handle is released (ADR 0081). */
const released = new FinalizationRegistry<{
  readonly run: RunScope;
  readonly value: ValueScope;
  readonly logger: Logger | undefined;
}>(({ run, value, logger }) => {
  value.released = true;
  logFailures(
    logger,
    takeFailures(run, (failure) => failure.value === value),
  );
});

/** Whether `result` is an answer that says its Run is no longer running. */
function saysEnded(result: unknown): boolean {
  return (
    typeof result === "object" &&
    result !== null &&
    "lifecycle" in result &&
    result.lifecycle !== "running"
  );
}

/**
 * What a handle of ID `id` in the Run of `run` reaches the engine through
 * (ADR 0078): each call fails with `closed`, with no round trip, once the
 * Run, the handle's `value` or a value above it is closed. The Run's own
 * calls, which have no `value`, also read their answer, since a Run report
 * says when the Run ended.
 */
function hostIn<Id>(
  reach: HandlesHost,
  run: RunScope,
  value: ValueScope | undefined,
  id: Id,
): HandleHost<Id, CollieOperationTypes> {
  const { calls } = reach;
  // A call on `value` is sent only once nothing stops it: a closed Run or
  // value, or a listener that threw of `value` or of the value that opened
  // or built it, which it raises in place.
  const ensureCallable = (operation: string): void => {
    ensureOpen(run, operation);
    if (isClosed(value)) {
      throw closedIn(
        run,
        operation,
        "the value it is called on is closed, or the one that opened it is",
        "Open another from its Run: a closed value never reopens.",
      );
    }
    const [failed] = takeFailures(
      run,
      (failure) => failure.value !== undefined && isWithin(value, failure.value),
    );
    if (failed !== undefined) {
      throw failed;
    }
  };
  // A listener is registered only where a call could be sent, and its
  // handle is then watched, so a failure nothing raised is logged once the
  // program releases it.
  const ensureListenable = (operation: string): void => {
    ensureCallable(operation);
    if (value !== undefined && !value.watched) {
      value.watched = true;
      released.register(host, { run, value, logger: reach.logger });
    }
  };
  // What tells `value` that a listener of `event` registered through `operation` threw.
  const failedListener = (operation: string, event: string, cause: unknown): void => {
    const error = new ListenerFailedError(
      `${operation}: the listener of \`${event}\` threw, so it was removed`,
      {
        fix: "Fix the listener, then listen again with `on`.",
        details: { event },
        cause,
      },
    );
    // Released first, nothing could raise it: it is logged.
    if (value?.released === true) {
      logFailures(reach.logger, [error]);
    } else {
      run.failures.push({ value, error });
    }
  };
  // What a listener of `event` registered through `operation` tells
  // `value`; with `opens`, it gets the value each event opens, whose own
  // listeners' failures `value` hears too.
  const listeningTo = <Payload>(
    operation: string,
    event: string,
    listener: Listener<Payload>,
    opens?: Opens<Payload>,
  ): Listening<Payload> => {
    const heard: Omit<Listening<Payload>, "listener" | "opened"> = {
      event,
      failed: (cause) => {
        failedListener(operation, event, cause);
      },
      // A call its Connection's close cancelled, or that stopped as its
      // value closed (a handler's attempt ending), ended with everything
      // else; any other error, such as `page_events_lost`, ended this
      // listener alone, and nothing else would say so.
      ended: (error) => {
        if (error instanceof CallCancelledError || error instanceof ClosedError) {
          return;
        }
        logError(reach.logger, `${operation}: the listener of \`${event}\` stopped`, {
          event,
          error,
        });
      },
    };
    if (opens === undefined) {
      return { ...heard, listener: readingWire(event, listener) };
    }
    const opened = new Opened(opens, readOnWire, (cause, thrower) => {
      failedListener(operation, thrower, cause);
    });
    return {
      ...heard,
      listener: (data: unknown, dropped) => {
        const payload = readOnWire(event, data);
        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- engine payloads are not validated beyond `hello`'s protocol version (STYLE.md): the payload is the event's, which `opens` builds its value from.
        return listener(opens.build(payload as never, opened.open(payload)), dropped);
      },
      opened,
    };
  };
  // The Run's own calls also read their answer, since a Run report says when the Run ended.
  const sent = async <Result>(
    operation: string,
    send: () => Promise<Result>,
    signal?: AbortSignal,
  ): Promise<Result> => {
    ensureCallable(operation);
    const isEnd =
      value === undefined &&
      (operation === "run.finish" || operation === "run.stop" || operation === "run.abort");
    const saveOnEnd = isEnd ? run.saveRecordingOnEnd : undefined;
    if (saveOnEnd !== undefined) {
      run.saveRecordingOnEnd = undefined;
    }
    let result: Result;
    try {
      result = await send();
    } catch (runError) {
      if (saveOnEnd !== undefined) {
        try {
          await saveOnEnd(signal);
        } catch {
          // The Run's own error takes precedence (ADR 0105).
        }
      }
      throw runError;
    }
    if (value === undefined && run.state === "running" && saysEnded(result)) {
      run.state = "ended";
    }
    if (saveOnEnd !== undefined) {
      await saveOnEnd(signal);
    } else if (
      value === undefined &&
      operation === "run.report" &&
      saysEnded(result) &&
      run.saveRecordingOnEnd !== undefined
    ) {
      const saveOnReport = run.saveRecordingOnEnd;
      run.saveRecordingOnEnd = undefined;
      await saveOnReport(signal);
    }
    return result;
  };
  const host: HandleHost<Id, CollieOperationTypes> = {
    id,
    connection: reach.connection,
    call<Name extends keyof CollieOperationTypes>(
      operation: Name,
      params: CollieOperationTypes[Name]["params"],
      options: CallOptions,
    ): Promise<CollieOperationTypes[Name]["result"]> {
      return sent(operation, () => calls.call(operation, params, options), options.signal);
    },
    raw: (operation, params, options) =>
      sent(operation, () => reach.raw(operation, params, options), options.signal),
    child: <ChildId>(childId: ChildId) => hostIn(reach, run, valueIn(value), childId),
    async close<Name extends keyof CollieOperationTypes>(
      operation: Name,
      params: CollieOperationTypes[Name]["params"],
    ): Promise<void> {
      if (value === undefined) {
        throw new TypeError("invariant: a Run closes through its own close(), never its host's");
      }
      // What its Run or the value above it closed is closed with it, and
      // the engine holds it no more: nothing is left to send.
      if (run.state === "closed" || isClosed(value)) {
        value.closed = true;
        return;
      }
      // A close the engine refuses, or that was never sent, closed nothing:
      // the next one sends again.
      value.closing ??= (async (): Promise<void> => {
        await calls.call(operation, params, {});
        value.closed = true;
      })();
      try {
        await value.closing;
      } catch (error) {
        value.closing = undefined;
        throw error;
      }
      raiseFailuresWithin(run, value, reach.logger);
    },
    listen<Name extends keyof CollieOperationTypes, Payload>(
      operation: Name,
      params: CollieOperationTypes[Name]["params"],
      event: string,
      listener: Listener<Payload>,
      opens?: Opens<Payload>,
    ): Subscription {
      ensureListenable(operation);
      return subscribe(
        (options) => reach.stream(operation, paramsOnWire(operation, params), options),
        listeningTo(operation, event, listener, opens),
      );
    },
    listenPublished<Name extends keyof CollieOperationTypes, Payload>(
      operation: Name,
      params: CollieOperationTypes[Name]["params"],
      event: string,
      param: string,
      listener: Listener<Payload>,
    ): Subscription {
      ensureListenable(operation);
      return subscribePublished(
        (options) => reach.stream(operation, paramsOnWire(operation, params), options),
        reach.published,
        (data) =>
          typeof data === "object" &&
          data !== null &&
          param in data &&
          Reflect.get(data, param) === id,
        listeningTo(operation, event, listener),
      );
    },
  };
  return host;
}

/** `params` of `operation` as the engine takes them, each declared field in its spelling (ADR 0099). */
function paramsOnWire(operation: keyof CollieOperationTypes, params: unknown): unknown {
  return toWire(params, collieWire.params[operation], collieWire.types);
}

/**
 * `listener`, which reads the payload of `event`, as the engine names it,
 * with each declared field in camelCase and each point in time a `Date`
 * (ADRs 0092 and 0099); the payload's own data keeps its keys.
 */
function readingWire<Payload>(event: string, listener: Listener<Payload>): Listener<Payload> {
  const path = wirePathOf(event);
  return path === undefined
    ? listener
    : (payload, dropped) =>
        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- engine payloads are not validated beyond `hello`'s protocol version (STYLE.md): the payload is the event's as the catalog types it.
        listener(fromWire(payload, path, collieWire.types) as Payload, dropped);
}

/** The payload of `event`, as the engine names it, read as `readingWire` reads it. */
function readOnWire(event: string, payload: unknown): unknown {
  return fromWire(payload, wirePathOf(event), collieWire.types);
}

/** How the payload of `event` is read, when it has fields to read. */
function wirePathOf(event: string): WirePath | undefined {
  const events: Readonly<Record<string, WirePath | undefined>> = collieWire.events;
  return Object.hasOwn(events, event) ? events[event] : undefined;
}

/** What stops a call given `given`, its own signal, that also stops when `signal` aborts. */
function alsoStoppedBy(given: AbortSignal | undefined, signal: AbortSignal): AbortSignal {
  return given === undefined ? signal : AbortSignal.any([given, signal]);
}

/** `calls`, each of which also stops when `signal` aborts. */
function signalled<Types extends Record<keyof Types, OperationTypes>>(
  calls: Caller<Types>,
  signal: AbortSignal,
): Caller<Types> {
  return {
    call<Name extends keyof Types & string>(
      operation: Name,
      params: Types[Name]["params"],
      options: CallOptions,
    ): Promise<Types[Name]["result"]> {
      return calls.call(operation, params, {
        signal: alsoStoppedBy(options.signal, signal),
        deadline: options.deadline,
      });
    },
  };
}

/** `calls`, with `attempt` attached to page-opening calls when absent. */
function withPageAttempt<Types extends Record<keyof Types, OperationTypes>>(
  calls: Caller<Types>,
  attempt: PageAttempt,
): Caller<Types> {
  return {
    call<Name extends keyof Types & string>(
      operation: Name,
      params: Types[Name]["params"],
      options: CallOptions,
    ): Promise<Types[Name]["result"]> {
      if (
        operation === "session.new_page" &&
        typeof params === "object" &&
        params !== null &&
        !("attempt" in params)
      ) {
        return calls.call(operation, { ...params, attempt }, options);
      }
      return calls.call(operation, params, options);
    },
  };
}

let pageIn: (
  run: Run,
  pageId: PageId,
  sessionId: SessionId,
  signal: AbortSignal,
  attempt?: PageAttempt,
) => Page;
let responseIn: (
  run: Run,
  pageId: PageId,
  sessionId: SessionId,
  signal: AbortSignal,
  response: PageResponse,
) => Response;
let openIn: (run: Run, operation: string) => void;
let attemptStoreIn: (run: Run, attempt: KeyValueStoreAttempt, signal: AbortSignal) => KeyValueStore;

/**
 * The Key-value store of `run` bound to `attempt`, what the engine runs a
 * handler of the Run for (ADR 0103): its writes are staged with the attempt
 * and its reads see them first. Its calls fail with `closed` once the Run
 * is, and each stops when `signal`, the attempt's, aborts.
 */
export function attemptStoreOf(
  run: Run,
  attempt: KeyValueStoreAttempt,
  signal: AbortSignal,
): KeyValueStore {
  return attemptStoreIn(run, attempt, signal);
}

/**
 * The page of ID `pageId` the engine lends a handler of `run` for one
 * attempt (ADR 0093), in its Session `sessionId`: a Collie `Page`, whose
 * calls fail with `closed` once the Run is, and each of which stops when
 * `signal`, the attempt's, aborts. Its `session()` is that Session, answered
 * without a call (ADR 0092), whose calls stop with `signal` too and attach
 * `attempt` when opening pages.
 */
export function pageOf(
  run: Run,
  pageId: PageId,
  sessionId: SessionId,
  signal: AbortSignal,
  attempt?: PageAttempt,
): Page {
  return pageIn(run, pageId, sessionId, signal, attempt);
}

/**
 * Wraps `response`, a `PageResponse` belonging to `pageId` of `run` in
 * `sessionId`, as a Collie `Response` whose body reads through that page's
 * host (ADR 0110).
 */
export function responseOf(
  run: Run,
  pageId: PageId,
  sessionId: SessionId,
  signal: AbortSignal,
  response: PageResponse,
): Response {
  return responseIn(run, pageId, sessionId, signal, response);
}

/**
 * Fails `operation` with `closed` once `run` is closed, as each of a Run's
 * own calls does: for a call a Product's Run type adds, such as a crawl's
 * `records()`.
 */
export function ensureRunOpen(run: Run, operation: string): void {
  openIn(run, operation);
}

/** A Run its program drives, opened by `start()` on a Connection. */
export class Run extends RunMembers implements AsyncDisposable {
  static {
    openIn = (run, operation) => {
      ensureOpen(run.#scope, operation);
    };
    const pageHostIn = (
      run: Run,
      pageId: PageId,
      sessionId: SessionId,
      signal: AbortSignal,
      attempt?: PageAttempt,
    ): {
      readonly sessionHost: HandleHost<SessionId, CollieOperationTypes>;
      readonly pageHost: HandleHost<PageId, CollieOperationTypes>;
    } => {
      const signalledCalls = signalled(run.#host.calls, signal);
      const calls =
        attempt === undefined ? signalledCalls : withPageAttempt(signalledCalls, attempt);
      const sessionHost = hostIn(
        {
          connection: run.#host.connection,
          calls,
          raw: (operation, params, options) =>
            run.#host.raw(operation, params, {
              ...options,
              signal: alsoStoppedBy(options.signal, signal),
            }),
          stream: (method, params, options) =>
            run.#host.stream(method, params, {
              ...options,
              signal: alsoStoppedBy(options.signal, signal),
            }),
          published: run.#host.published,
          logger: run.#host.logger,
        },
        run.#scope,
        valueIn(undefined),
        sessionId,
      );
      return { sessionHost, pageHost: sessionHost.child(pageId) };
    };
    pageIn = (run, pageId, sessionId, signal, attempt) => {
      const { sessionHost, pageHost } = pageHostIn(run, pageId, sessionId, signal, attempt);
      return new Page(pageHost, new Session(sessionHost));
    };
    responseIn = (run, pageId, sessionId, signal, response) => {
      const { pageHost } = pageHostIn(run, pageId, sessionId, signal);
      return new Response(pageHost, response);
    };
    attemptStoreIn = (run, attempt, signal) =>
      new KeyValueStore(
        keyValueStoreHost(
          signalled(run.#host.calls, signal),
          (method, params, opened) => run.#host.stream(method, params, opened),
          attempt,
        ),
        run.#scope.id,
        (operation) => {
          signal.throwIfAborted();
          ensureOpen(run.#scope, operation);
        },
      );
  }

  readonly #host: RunHost;
  readonly #scope: RunScope;
  /** Whether the Run outlives its program (ADR 0102): its close then frees only the value. */
  readonly #detached: boolean;
  /** Active `run.borrow()` relays owned by this Run, ended on `run.close()` / `Collie.close()`. */
  readonly #borrows = new Set<ActiveBorrow>();
  /** Borrowed Sessions keyed by Session ID so two borrowed pages in one context share one Session. */
  readonly #borrowedSessions = new Map<
    SessionId,
    {
      readonly scope: ValueScope;
      readonly session: Session;
      readonly borrows: Set<ActiveBorrow>;
    }
  >();
  #closing: Promise<void> | undefined;
  /**
   * The Run's Key-value store (ADR 0103), kept in its run state across a
   * resume. Its writes commit at once, whoever makes them: inside a crawl's
   * handler, which every attempt runs again, reach the store through the
   * context's `run` instead, whose writes commit with the attempt.
   */
  readonly keyValueStore: KeyValueStore;

  /**
   * @internal The Connection's start opens a Run; a program never
   * constructs one. A `detached` start's Run outlives its program.
   */
  constructor(host: RunHost, started: RunStarted, detached = false, recordPath?: string) {
    const scope: RunScope = {
      id: started.runId,
      operationNames: host.operationNames,
      state: started.lifecycle === "running" ? "running" : "ended",
      failures: [],
    };
    const handleHost = hostIn(host, scope, undefined, started.runId);
    super(handleHost, started);
    this.#host = host;
    this.#scope = scope;
    this.#detached = detached;
    if (recordPath !== undefined && host.connection.engine().kind !== "attached") {
      scope.saveRecordingOnEnd = async (signal) => {
        try {
          await saveFile<RecordingSaved>(
            host.connection,
            "recording.save_as",
            { run_id: scope.id, filename: basename(recordPath) },
            recordPath,
            { call: "saveRecording", signal },
          );
        } catch (writeError) {
          await reportRecordingWriteFailure(host, scope.id, recordPath, writeError);
          throw writeError;
        }
      };
    }
    this.keyValueStore = new KeyValueStore(
      keyValueStoreHost(host.calls, (method, params, opened) =>
        host.stream(method, params, opened),
      ),
      scope.id,
      (operation) => {
        ensureOpen(scope, operation);
      },
    );
    holdInRealm(this);
  }

  /** The Run's ID, which names it for good. Read without a round trip. */
  id(): string {
    return this.#scope.id;
  }

  /**
   * Saves a Run's recorded Response recording as a WARC 1.1 file, whole or not
   * at all (ADRs 0105 and 0116). An Attached engine given the program's path
   * writes it through a hidden temporary file beside it, synced and renamed
   * over it, creating missing folders and replacing a file there; any other
   * engine writes nothing on its own machine and sends the file in `$/chunk`
   * notifications of at most 64 KiB, one per credit granted with `$/credit`,
   * for the SDK to write. A Run that recorded no responses raises
   * `recording_invalid`. Before replacement, a path that cannot be written
   * raises `path_not_writable` and full or failing storage `file_write_failed`,
   * leaving the path as it was; if folder synchronization fails after
   * replacement, raises `file_write_failed` with `replaced: true` and
   * `durability: "uncertain"`.
   *
   * @experimental
   */
  async saveRecording(
    path: string,
    options: { readonly signal?: AbortSignal | undefined } = {},
  ): Promise<RecordingSaved> {
    warnEntry(collieOperations, "recording.save_as");
    ensureOpen(this.#scope, "recording.save_as");
    return saveFile<RecordingSaved>(
      this.#host.connection,
      "recording.save_as",
      { run_id: this.#scope.id, filename: basename(path) },
      path,
      { call: "saveRecording", signal: options.signal },
    );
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
   * What the Run runs with (ADR 0083), its own `settings` over its
   * Connection's, named by its Run ID: each setting under `keys`, each a
   * key or a prefix of keys such as `timeout`, every one when left out,
   * with the origin that set it too, as `goodfetch config explain` shows
   * them. A Run that is no longer live fails with `run_not_found`, and a
   * closed Run's value with `closed`.
   */
  async explainSettings(keys?: readonly string[]): Promise<SettingsExplanation> {
    ensureOpen(this.#scope, "config.explain");
    return this.#host.calls.call(
      "config.explain",
      { runId: this.#scope.id, ...(keys === undefined ? {} : { keys: [...keys] }) },
      {},
    );
  }

  /**
   * Reads a Run's progress: what it does and why it waits. Without `after`,
   * it answers at once; given `after`, the position of the value the reader
   * last read, it waits for a change and answers the latest value, so values
   * in between are coalesced. The value whose `last` is true ends the
   * sequence: the Run ended, and its `lifecycle` and `stop_reason` say how,
   * or no engine works it (`writer: none`) until a start with its Run ID
   * resumes it. A Run another engine works is read through that engine, the
   * owner the Run index names, and one no engine works from its committed
   * state; a read never takes the Run's writer lock. A Run ID the Run index
   * does not list fails with `run_not_found`.
   *
   * Read with `for await` (ADR 0102): its first read, without `after`, is
   * sent when it is called, and each next one, after the last value read,
   * once the program asks for it, so values it did not read in time
   * coalesce; `stopReason` is the value's `stop_reason`. `break`,
   * `return()`, `close()`, `using`, the signal or releasing it unread
   * cancel its read at once. On a closed Run it throws `closed`, sending
   * nothing.
   *
   * @experimental
   */
  progress(options: { readonly signal?: AbortSignal | undefined } = {}): Sequence<RunProgress> {
    warnEntry(collieOperations, "run.progress");
    ensureOpen(this.#scope, "run.progress");
    const scope = this.#scope;
    const calls = this.#host.calls;
    let take: (() => RunProgress | undefined) | undefined;
    return new Sequence({
      open: (opened) => {
        const reading = followed<RunProgress>(
          {
            read: async (after, signal) => {
              ensureOpen(scope, "run.progress");
              const params = { runId: scope.id, ...(after === undefined ? {} : { after }) };
              return calls.call("run.progress", params, { signal });
            },
            position: (value) => value.position,
            last: (value) => value.last,
          },
          opened,
        );
        take = reading.take;
        return reading.stream;
      },
      itemOf: (method) => (method === FOLLOWED_VALUE ? take?.() : undefined),
      // One read at a time, the next sent once the program read the last.
      credits: 1,
      regrant: 1,
      signal: options.signal,
    });
  }

  /**
   * Undeclared calls run again whenever the code runs again (ADR 0003). Name
   * the Run with a fixed Run ID when declaring Effects so a restart finds them
   * in the Effect journal.
   *
   * Declares an Effect (ADR 0106): writes its entry in the Run's Effect
   * journal before its body starts and answers `perform` with the entry and an
   * `idempotency_key`, or the journal's answer, `journal` with the output an
   * earlier attempt or start returned or `reconciled` after a person's "it
   * happened", when the body must not run. An uncertain Effect raises
   * `effect_uncertain`; a key declared again in one attempt while its body runs
   * or after its answer raises `effect_key_reused`; across attempts of one
   * namespace, the call waits until a body still running under its key is
   * judged. Called by the SDKs' `run.effect` only.
   *
   * Records how an Effect's body ended (ADR 0106), judged by whether the engine
   * sent anything for it: a body that returned a value the Effect journal keeps
   * is `done` and never runs again; one that did not, with nothing sent or
   * repeatable, is `dropped`, and runs at its next declaration; one that sent
   * something and is not repeatable is `uncertain` until a person reconciles
   * it. A returned value larger than `effect.output.max_size` with nothing sent
   * raises `effect_output_invalid`. Called by the SDKs' `run.effect` only.
   *
   * @experimental
   */
  async effect<T>(
    key: string,
    body: (effect: Effect) => Promise<T> | T,
    options?: EffectOptions,
  ): Promise<EffectResult<T>> {
    ensureOpen(this.#scope, "effect.open");
    return runEffect(this.#host.calls, this.#scope.id, key, body, options);
  }

  /**
   * Relays the program's own Chromium-family browser (Playwright or Puppeteer)
   * over the SDK's JSON-RPC connection with no port, under credits (ADRs 0056,
   * 0078 and 0089). Each borrowed browser context maps to one Session of the
   * Run, never closed by Collie; results are unguarded, Secrets raise
   * `secret_input_refused`, `session.save_identity` raises
   * `session_not_savable`, and Playwright's Firefox or WebKit raises
   * `borrow_requires_cdp`. `$/cancel` or retiring the browser ends the borrow.
   *
   * Pass a Playwright or Puppeteer page to get a Collie `Page`, or a browser to
   * get a `Session`. Borrow a crawler handler's page in the scoped form
   * (`await using page = await run.borrow(crawlerPage)`) so the borrow ends
   * with the handler; ending a borrow never closes the caller's page or
   * browser, and closing the page from the crawler makes the Collie `Page`
   * report `closed`. A second Run borrowing the same browser raises
   * `browser_borrowed`.
   *
   * **Turn-taking rule (ADR 0114):** on a borrowed page, the program and Collie
   * take turns — await each Collie call before the crawler's own driver acts on
   * that page again. The other driver's keystrokes, pointer moves, DOM writes
   * within a document, and same-document navigations are invisible to Collie;
   * an AI verb whose document a navigation it did not start replaces fails with
   * `page_navigated_during_call`. `borrow()` has no `exclusive` option;
   * `exclusive` stays a `cdp_url` declaration.
   *
   * **What a borrow keeps:** the Effect journal, Plans, Success checks, Usage
   * and Limits.
   *
   * **What a borrow loses:** the Guard's guarantee, typed Secrets, egress
   * enforced below the browser (interception only), stealth, the Session pool,
   * and resuming elsewhere.
   *
   * @experimental
   */
  borrow(page: BorrowablePage, options?: BorrowOptions): Promise<Page>;
  borrow(browser: BorrowableBrowser, options?: BorrowOptions): Promise<Session>;
  async borrow(
    target: BorrowablePage | BorrowableBrowser,
    options?: BorrowOptions,
  ): Promise<Page | Session> {
    warnEntry(collieOperations, "run.borrow");
    ensureOpen(this.#scope, "run.borrow");
    const active = await startBorrow(this.#host.connection, this.#scope.id, target, options);
    this.#borrows.add(active);
    const sessionEntry = this.#borrowedSessionFor(active.sessionId);
    sessionEntry.borrows.add(active);

    if (active.pageId !== undefined) {
      const pageScope = valueIn(sessionEntry.scope);
      const basePageHost = hostIn(this.#host, this.#scope, pageScope, active.pageId);
      const pageHost: HandleHost<PageId, CollieOperationTypes> = {
        ...basePageHost,
        close: async () => {
          if (this.#scope.state === "closed" || isClosed(pageScope)) {
            pageScope.closed = true;
            return;
          }
          pageScope.closing ??= (async () => {
            await active.end();
            pageScope.closed = true;
          })();
          try {
            await pageScope.closing;
          } catch (error) {
            pageScope.closing = undefined;
            throw error;
          }
          raiseFailuresWithin(this.#scope, pageScope, this.#host.logger);
        },
      };
      active.onEnded(() => {
        pageScope.closed = true;
        this.#borrows.delete(active);
        sessionEntry.borrows.delete(active);
      });
      return new Page(pageHost, sessionEntry.session);
    }

    active.onEnded(() => {
      this.#borrows.delete(active);
      sessionEntry.borrows.delete(active);
    });
    return sessionEntry.session;
  }

  #borrowedSessionFor(sessionId: SessionId): {
    readonly scope: ValueScope;
    readonly session: Session;
    readonly borrows: Set<ActiveBorrow>;
  } {
    const existing = this.#borrowedSessions.get(sessionId);
    if (existing !== undefined && !existing.scope.closed) {
      return existing;
    }
    const scope = valueIn(undefined);
    const borrows = new Set<ActiveBorrow>();
    const baseHost = hostIn(this.#host, this.#scope, scope, sessionId);
    const sessionHost: HandleHost<SessionId, CollieOperationTypes> = {
      ...baseHost,
      close: async (operation, params) => {
        if (this.#scope.state === "closed" || isClosed(scope)) {
          scope.closed = true;
          return;
        }
        scope.closing ??= (async () => {
          if (this.#host.reachable()) {
            try {
              await this.#host.calls.call(operation, params, {});
            } catch (error) {
              // If the Session already ended with its borrow, still end relays cleanly.
              if (!(error instanceof ClosedError)) {
                throw error;
              }
            }
          }
          for (const borrow of Array.from(borrows)) {
            await borrow.end();
          }
          scope.closed = true;
          this.#borrowedSessions.delete(sessionId);
        })();
        try {
          await scope.closing;
        } catch (error) {
          scope.closing = undefined;
          throw error;
        }
        raiseFailuresWithin(this.#scope, scope, this.#host.logger);
      },
    };
    const entry = { scope, session: new Session(sessionHost), borrows };
    this.#borrowedSessions.set(sessionId, entry);
    return entry;
  }

  /**
   * Leaving the scope or `close()` stops the Run with a Checkpoint.
   * `finish()` ends it.
   *
   * Closes the Run's value; idempotent. A Run still running is stopped
   * first, `stopped` and `incomplete` as an abort by its Client, and can be
   * resumed by starting its Run ID again; a Run started `detached` is not
   * stopped, since it outlives its program. A listener of one of its values
   * that threw and that nothing raised yet is raised then, as
   * `listener_failed`, once the Run is closed.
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
  async close(): Promise<void> {
    warnEntry(collieOperations, "run.abort");
    this.#closing ??= this.#close();
    await this.#closing;
    // After the close, so each failure is raised once, by whichever close takes it.
    raiseFailuresWithin(this.#scope, undefined, this.#host.logger);
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }

  async #close(): Promise<void> {
    const stops = this.#scope.state === "running" && !this.#detached;
    this.#scope.state = "closed";
    const saveOnEnd = stops ? this.#scope.saveRecordingOnEnd : undefined;
    if (saveOnEnd !== undefined) {
      this.#scope.saveRecordingOnEnd = undefined;
    }
    try {
      for (const borrow of Array.from(this.#borrows)) {
        await borrow.end();
      }
      this.#borrowedSessions.clear();
      if (stops && this.#host.reachable()) {
        try {
          await this.#host.calls.call("run.abort", { runId: this.#scope.id }, {});
        } catch (runError) {
          if (saveOnEnd !== undefined) {
            try {
              await saveOnEnd(undefined);
            } catch {
              // The Run's own error takes precedence (ADR 0105).
            }
          }
          throw runError;
        }
        if (saveOnEnd !== undefined) {
          await saveOnEnd(undefined);
        }
      }
    } finally {
      this.#host.forget(this);
    }
  }
}

const RECORDING_WRITE_FAILURE_CODES: ReadonlySet<string> = new Set([
  "file_write_failed",
  "path_not_writable",
]);

/**
 * Reports a program-side Response recording publication failure to the Daemon
 * so the ended Run's report retains a `RunWarning` carrying the path and
 * structured details (ADRs 0105 and 0116). Called only on the failure path;
 * never masks the write error or the Run's own error.
 */
async function reportRecordingWriteFailure(
  host: RunHost,
  runId: string,
  recordPath: string,
  error: unknown,
): Promise<void> {
  if (!isGoodfetchError(error) || !RECORDING_WRITE_FAILURE_CODES.has(error.code)) {
    return;
  }
  const details: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(error.details)) {
    if (value !== undefined) {
      details[key] = value;
    }
  }
  const reportedPath = typeof details["path"] === "string" ? details["path"] : recordPath;
  const params: Record<string, unknown> = {
    run_id: runId,
    code: error.code,
    message: error.message,
    path: reportedPath,
    ...(Object.keys(details).length > 0 ? { details } : {}),
  };
  try {
    await host.raw("recording.report_write_failure", params, {});
  } catch {
    // Best-effort warning persistence; never mask the write error or Run error.
  }
}

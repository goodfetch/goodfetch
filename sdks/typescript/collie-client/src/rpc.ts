// Request correlation and cancellation over one transport (ADR 0038): any
// number of calls in flight, each answered by its id; an aborted call's
// `$/cancel`; the requests the engine sends its Client, such as Foxhound's
// `crawl_request.handle`, each answered by what its owner serves, and
// stopped by the engine's `$/cancel`; and the end of the transport, which
// fails every call still waiting with the reason the Connection gives and
// stops every request still served. At most the engine's cap of calls,
// which `hello`'s result advertises, are in flight; the rest wait in a
// queue, sent in the order they were made as answers free their places,
// each failing alone when its own timeout passes or its signal aborts
// there, never sent (ADR 0038). What waits is bounded: past its bound on
// calls waiting, sent or queued, or on bytes waiting to be written, a new
// call is refused at once. Once told how (`relinkWith`), as a remote
// Daemon's Connection is, a Channel whose link drops reaches its engine
// again by itself, within `timeout.connect` (spec 606): it holds every call
// meanwhile, greets the new link ahead of them, then sends again, by the
// same id, each call in flight at the drop that is a read or an idempotent
// write, and a stream it can resume; every other one fails with
// `connection_lost`, never sent again (ADR 0079).
import type { CallDeadline } from "./caller.ts";
import { replyOfError } from "./errors.ts";
import {
  inCall,
  markLocalValidation,
  type ErrorLimit,
  type OperationNames,
} from "./goodfetch-error.ts";
import { encodeMessage, isRecord, LineDecoder, type Message, type MessageId } from "./framing.ts";
import {
  DEFAULT_MAX_PENDING_CALLS,
  DEFAULT_MAX_QUEUED_WRITE_BYTES,
} from "./generated/connection.ts";
import {
  CallCancelledError,
  ConnectionLostError,
  ConnectionOverloadedError,
  DeadlineExceededError,
  GoodfetchError,
  SettingInvalidError,
} from "./generated/errors.ts";
/** The key that sets how long reaching the engine waits (`project-file.ts`'s `TIMEOUT_CONNECT`). */
const TIMEOUT_CONNECT = "timeout.connect";
import { reconnectDelay } from "./reconnect.ts";

/** The notification that cancels a call in flight (ADR 0038), `goodfetch-protocol`'s `connection::CANCEL`. */
const CANCEL = "$/cancel";

/** The longest delay a timer keeps, in milliseconds: a longer one fires at once. */
const LONGEST_TIMER = 2 ** 31 - 1;

/**
 * The `deadline_exceeded` of a phase `limit` bounds, whose wait for
 * `waitedFor` started at `startedAt` (ADR 0080).
 */
export function phaseExceeded(
  message: string,
  fix: string,
  limit: ErrorLimit,
  startedAt: number,
  waitedFor: "hello" | "close" | "calls_in_flight",
): DeadlineExceededError {
  return new DeadlineExceededError(message, {
    code: "deadline_exceeded",
    group: "deadline_exceeded",
    retryable: true,
    fix,
    limit,
    details: {
      elapsed: Math.max(0, Date.now() - startedAt),
      waited_for: waitedFor,
    },
  });
}

/**
 * The bytes a Connection runs over: the engine's to read and the Client's
 * to write, newline-delimited JSON-RPC each way. An Attached engine's stdio
 * gives one, and so does the Scripted engine's in-process player.
 */
export type Transport = ReadableWritablePair<Uint8Array, Uint8Array>;

const TRANSPORT_BUFFERED_BYTES = new WeakMap<Transport, () => number>();

/**
 * Registers an internal reader for unsent bytes buffered inside `transport`
 * (such as `WebSocket.bufferedAmount`) without widening the public `Transport`
 * type. `Channel` counts these alongside bytes pending in `writable` when
 * enforcing `maxQueuedWriteBytes`.
 */
export function registerBufferedBytes(transport: Transport, bufferedBytes: () => number): void {
  TRANSPORT_BUFFERED_BYTES.set(transport, bufferedBytes);
}

/** How the engine's side of a transport ended. */
export type TransportEnd =
  /** Its bytes ended. */
  | { readonly kind: "ended" }
  /** Reading them failed. */
  | { readonly kind: "failed"; readonly cause: unknown }
  /** The engine's side rejected a write, whatever its bytes to read still do. */
  | { readonly kind: "write_failed"; readonly cause: unknown }
  /** It sent a line that is no JSON-RPC message. */
  | { readonly kind: "invalid"; readonly line: string };

/** What a channel's owner decides about its end and its replies. */
export interface ChannelOwner {
  /**
   * The error every waiting and later call fails with once the transport
   * ended, which each such call gets a copy of headed by its operation.
   */
  ended(end: TransportEnd): Promise<GoodfetchError>;
  /**
   * Each operation's name in TypeScript form, which heads the runtime's own
   * errors of a call (ADR 0079); a call whose operation it lacks is headed
   * by its catalog name.
   */
  readonly operationNames: OperationNames;
  /** The error a JSON-RPC `error` reply raises. */
  failure(error: unknown): GoodfetchError;
  /**
   * Serves a request the engine sent, such as Foxhound's
   * `crawl_request.handle`: answers its result, or rejects with the error
   * its reply carries. `signal` aborts once the engine cancels the request
   * or the transport ends. Answers `undefined` for a method the Client does
   * not serve, which is replied to as JSON-RPC's unknown method; when left
   * out, every request is.
   */
  readonly serve?:
    | ((method: string, params: unknown, signal: AbortSignal) => Promise<unknown> | undefined)
    | undefined;
  /**
   * Hears each notification that names no call, such as the engine's
   * `$/log`; when left out, they are dropped.
   */
  readonly notified?: ((method: string, params: unknown) => void) | undefined;
}

/** What an operation is to a reconnect (ADR 0011): a read or an idempotent write is sent again, an Effect never (ADR 0079). */
export type OperationClass = "read" | "idempotent_write" | "effect";

/** Each operation's class, by its catalog name. */
export type OperationClasses = Readonly<Record<string, OperationClass>>;

/** How a Channel reaches its engine again once its link dropped (spec 606). */
export interface ChannelRelinking {
  /** Whether a call of `method` in flight at the drop is sent again: a read's or an idempotent write's (ADR 0079). */
  resends(method: string): boolean;
  /** How long reaching the engine again may take, counted from the drop, in milliseconds: `timeout.connect`, or `null` for no bound. */
  readonly within: number | null;
  /** Aborts once the Connection closes, which ends the Channel as though it had not reconnected. */
  readonly signal: AbortSignal;
  /** Opens a new link to the engine; `signal` aborts once the attempt is given up. */
  reopen(signal: AbortSignal): Promise<Transport>;
  /**
   * Greets the engine over a new link, as `hello` does, through `call`,
   * whose calls go ahead of every call held meanwhile and are never sent
   * again. Rejecting gives up reaching the engine, with that error.
   */
  greet(call: (method: string, params: unknown) => Promise<unknown>): Promise<void>;
  /**
   * The error every waiting and later call fails with once no attempt
   * reached the engine within `within`: `cause` is why the last one failed.
   */
  gaveUp(cause: unknown): GoodfetchError;
}

/** What a Connection lets wait before it refuses a new call with `connection_overloaded`. */
export interface ChannelBounds {
  /** How many calls may wait for their answer at once; 10,000 when left out. */
  readonly maxPendingCalls?: number | undefined;
  /**
   * How many bytes may wait to be written to the engine (including transport-
   * buffered outbound bytes such as `WebSocket.bufferedAmount`); 64 MiB when
   * left out.
   *
   * Single-message-when-queue-empty contract: when zero bytes are currently
   * waiting or buffered, a single message larger than this bound is still
   * accepted so a small configured bound cannot deadlock the Connection; any
   * subsequent call while those bytes remain unwritten or buffered is refused
   * with `connection_overloaded`.
   */
  readonly maxQueuedWriteBytes?: number | undefined;
}

/**
 * One of the Client's own bounds, a setting of `connect()`'s own `settings`
 * alone (issue 2518): its key as the wire and the engine's details write
 * it, as a program writes it, and its default.
 */
export interface Bound {
  readonly key: string;
  readonly spelled: string;
  readonly fallback: number;
}

/** The bound on calls waiting for their answer. */
export const PENDING_CALLS: Bound = {
  key: "connection.max_pending_calls",
  spelled: "connection.maxPendingCalls",
  fallback: DEFAULT_MAX_PENDING_CALLS,
};

/** The bound on bytes waiting to be written. */
export const QUEUED_WRITE_BYTES: Bound = {
  key: "connection.max_queued_write_bytes",
  spelled: "connection.maxQueuedWriteBytes",
  fallback: DEFAULT_MAX_QUEUED_WRITE_BYTES,
};

/** A Connection's bounds, each given or its default. */
export interface CheckedBounds {
  readonly maxPendingCalls: number;
  readonly maxQueuedWriteBytes: number;
}

/**
 * `bounds` with each default filled in.
 *
 * @throws {SettingInvalidError} when a bound is no whole number of 1 or
 * more: such a bound would refuse every call, or none.
 */
export function boundsOf(bounds: ChannelBounds): CheckedBounds {
  return {
    maxPendingCalls: wholeBound(PENDING_CALLS, bounds.maxPendingCalls),
    maxQueuedWriteBytes: wholeBound(QUEUED_WRITE_BYTES, bounds.maxQueuedWriteBytes),
  };
}

/**
 * The Connection's `bound`, `given` or its default when left out.
 *
 * @throws {SettingInvalidError} when it is no whole number of 1 or more.
 */
export function wholeBound(bound: Bound, given: unknown): number {
  const value = given ?? bound.fallback;
  if (typeof value === "number" && Number.isSafeInteger(value) && value >= 1) {
    return value;
  }
  const shown = typeof value === "number" ? String(value) : (JSON.stringify(value) ?? typeof value);
  const reason = `${shown} is no whole number of 1 or more`;
  throw markLocalValidation(
    new SettingInvalidError(`\`${bound.spelled}\` is not valid: ${reason}`, {
      fix: `Set \`${bound.spelled}\` in connect()'s settings to a whole number of 1 or more, or leave it out for its default of ${bound.fallback}.`,
      details: { key: bound.key, layer: "run", reason },
    }),
  );
}

interface Waiting {
  /** The call's operation, by its catalog name. */
  readonly method: string;
  resolve(result: unknown): void;
  reject(error: unknown): void;
  /** Hears the notifications the engine sends for this call, such as a stream's `$/events`. */
  notified: ((method: string, params: unknown) => void) | undefined;
  /** What it is sent again with on a new link; `undefined` when it never is. */
  readonly again: (() => Resent) | undefined;
  /** The exact encoded request first dispatched on the wire, preserved across permitted resends. */
  dispatched: Uint8Array | undefined;
  /** Invoked once the request has been written to the wire. */
  readonly onDispatch: (() => void) | undefined;
  /** In-flight timeout timer when `deadline.rewriteTimeoutParam === false`. */
  inFlightTimer: ReturnType<typeof setTimeout> | undefined;
  /** Reduced explicit wire timeout (ms) sent on first dispatch if queue wait lowered it. */
  firstDispatchedTimeoutMs: number | undefined;
  /** Its timeout, which fails it while the Client holds it back; `undefined` for none. */
  readonly deadline: HeldDeadline | undefined;
}

/** Whether `value` is a positive whole number of milliseconds (`>= 1`). */
function isPositiveWholeMillis(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 1;
}

/** Whether `deadline` has already elapsed at the current clock time. */
function isExpired(deadline: HeldDeadline): boolean {
  return deadline.startedAt + deadline.limit.value - Date.now() <= 0;
}

/**
 * A call's timeout, counted from when the call was made (ADR 0080): its
 * own, or its setting's as `hello`'s result resolved it.
 */
interface HeldDeadline {
  /** The setting that bounds it, at the layer that set it. */
  readonly limit: ErrorLimit & { readonly value: number };
  /** Whether the program gave it as the call's own `timeout`, which the call is sent with. */
  readonly own: boolean;
  /** Whether leaving the queue rewrites `params.timeout` with the remaining milliseconds. */
  readonly rewriteTimeoutParam: boolean;
  readonly startedAt: number;
}

/**
 * `deadline` counted from now: the call's own timeout, else its setting's
 * among `settings`, or `undefined` when neither bounds it.
 */
function heldDeadline(
  deadline: CallDeadline | undefined,
  settings: ReadonlyMap<string, ErrorLimit>,
): HeldDeadline | undefined {
  if (deadline === undefined || deadline.value === null) {
    return undefined;
  }
  const startedAt = Date.now();
  const rewriteTimeoutParam = deadline.rewriteTimeoutParam !== false;
  if (deadline.value !== undefined) {
    if (!isPositiveWholeMillis(deadline.value)) {
      return undefined;
    }
    const limit = {
      key: deadline.key,
      value: deadline.value,
      layer: "run",
      origin: "argument",
    } as const;
    return { limit, own: true, rewriteTimeoutParam, startedAt };
  }
  const setting = settings.get(deadline.key);
  const value = setting?.value;
  return setting === undefined || !isPositiveWholeMillis(value)
    ? undefined
    : { limit: { ...setting, value }, own: false, rewriteTimeoutParam, startedAt };
}

/**
 * Remaining explicit timeout milliseconds when leaving the queue, or
 * `undefined` when no full millisecond elapsed (zero re-encode on nominal
 * calls; ADR 0038, 2026-12-28).
 */
function reducedTimeLeftMs(deadline: HeldDeadline): number | undefined {
  const left = Math.ceil(deadline.startedAt + deadline.limit.value - Date.now());
  return left >= deadline.limit.value ? undefined : Math.max(left, 1);
}

/**
 * The request of the call `id` of `method` with `params`, sent once it
 * left the queue with `leftMs` remaining of its own timeout (ADR 0080;
 * issue 3193).
 */
function withTimeLeft(id: MessageId, { method, params }: Timed, leftMs: number): Uint8Array {
  return encodeMessage({ id, method, params: { ...params, timeout: leftMs } });
}

/** A queued call whose own timeout it is sent with: what it is encoded from again. */
interface Timed {
  readonly method: string;
  readonly params: Readonly<Record<string, unknown>>;
  readonly deadline: HeldDeadline;
}

/** A call as it is sent again on a new link: its request, then the notifications naming it. */
interface Resent {
  readonly request: Uint8Array;
  readonly notes: Uint8Array[];
}

/** What a stream is sent again with on a new link, such as `events.subscribe` after the last event read. */
export interface Resumed {
  readonly params: unknown;
  /** The credits the stream still had at the drop, granted again with `$/credit`. */
  readonly credits: number;
}

/** The options of one call. */
export interface ChannelCallOptions {
  /** Cancels the call in flight, rejecting it with the signal's reason; a queued call is never sent. */
  readonly signal?: AbortSignal | undefined;
  /**
   * The call's own timeout, which fails it with `deadline_exceeded` while
   * the Client holds it back: in the queue, or while it reaches the engine
   * again.
   */
  readonly deadline?: CallDeadline | undefined;
  /** When `false`, suppresses automatic transport resend on reconnect (ADR 0081). */
  readonly resend?: boolean | undefined;
  /** Invoked once the request has been written to the wire. */
  readonly onDispatch?: (() => void) | undefined;
}

/** A call the Client holds back while the engine's cap of calls is in flight. */
interface Queued {
  /** Its encoded request, sent once a place frees. */
  readonly request: Uint8Array;
  /** Fails it once its own timeout passes in the queue. */
  timer: ReturnType<typeof setTimeout> | undefined;
  /** The encoded notifications naming it, such as its `$/credit`, sent right after it. */
  readonly notes: Uint8Array[];
  /** A call the program gave its own timeout, sent with what is left of it. */
  readonly timed?: Timed | undefined;
  /** Its queue/hold deadline, checked again right before dispatch. */
  readonly deadline?: HeldDeadline | undefined;
}

/** The id a notification's params name, such as a `$/credit`'s call. */
function namedId(params: unknown): MessageId | undefined {
  const named =
    typeof params === "object" && params !== null && "id" in params ? params.id : undefined;
  return typeof named === "number" || typeof named === "string" ? named : undefined;
}

/** The options of a call that stays in flight while the engine streams to it. */
export interface ChannelOpenOptions extends ChannelCallOptions {
  /** Hears each notification whose params name the call's id, such as `$/events` or `$/chunk`. */
  readonly notified?: ((method: string, params: unknown) => void) | undefined;
  /**
   * What the stream is sent again with on a new link, read at the drop.
   * A stream without one is never sent again: its engine would stream it
   * from its start.
   */
  readonly resume?: (() => Resumed) | undefined;
}

/** The ends of one link to the engine, and how they went. */
interface Link {
  readonly writer: WritableStreamDefaultWriter<Uint8Array>;
  readonly reader: ReadableStreamDefaultReader<Uint8Array>;
  /** Unsent bytes held inside the underlying transport (e.g., `WebSocket.bufferedAmount`). */
  readonly bufferedBytes: (() => number) | undefined;
  /** The first write the engine's side rejected, which ends the link. */
  writeFailure: { readonly cause: unknown } | undefined;
  /** How stopping the engine's bytes went, once it was asked for. */
  readingStopped: Promise<{ readonly cause: unknown } | undefined> | undefined;
}

function linkOf(transport: Transport): Link {
  return {
    writer: transport.writable.getWriter(),
    reader: transport.readable.getReader(),
    bufferedBytes: TRANSPORT_BUFFERED_BYTES.get(transport),
    writeFailure: undefined,
    readingStopped: undefined,
  };
}

/** How an attempt to reach the engine again went. */
type Attempt =
  /** The new link is greeted, and read until `reading` settles with its end. */
  | { readonly kind: "greeted"; readonly reading: Promise<TransportEnd> }
  /** The greeting was refused: no attempt follows. */
  | { readonly kind: "refused"; readonly failure: GoodfetchError }
  /** The new link sent a line that is no message, the engine's fault: no attempt follows. */
  | { readonly kind: "invalid"; readonly end: TransportEnd }
  /** No link came of it, for `cause`. */
  | { readonly kind: "failed"; readonly cause: unknown };

/** Why the engine's side of a link ended, as a cause. */
function causeOf(end: TransportEnd): unknown {
  switch (end.kind) {
    case "ended":
      return undefined;
    case "failed":
    case "write_failed":
      return end.cause;
    case "invalid":
      return new TypeError(`the engine sent a line that is no JSON-RPC message: ${end.line}`);
    default: {
      const unknown: never = end;
      return unknown;
    }
  }
}

/** Waits `delay` milliseconds: `false` once `signal` aborted first. */
function waited(delay: number, signal: AbortSignal): Promise<boolean> {
  return new Promise((resolve) => {
    if (signal.aborted) {
      resolve(false);
      return;
    }
    const stop = (): void => {
      clearTimeout(timer);
      resolve(false);
    };
    const timer = setTimeout(() => {
      signal.removeEventListener("abort", stop);
      resolve(true);
    }, delay);
    signal.addEventListener("abort", stop, { once: true });
  });
}

/**
 * The error a call in flight when its link dropped fails with, never sent
 * again: an Effect, whose journal says whether it happened (ADR 0079).
 */
function lostCall(): ConnectionLostError {
  return new ConnectionLostError(
    "the Connection to the engine dropped before the call was answered, so whether it took effect is unknown, and it was not sent again",
    {
      fix: "Check the Run's Effect journal for whether it happened before making the call again: the Client reaches the engine again by itself.",
    },
  );
}

/** The error a stream open when its link dropped fails with, when it cannot be resumed. */
function lostStream(): ConnectionLostError {
  return new ConnectionLostError(
    "the Connection to the engine dropped while the stream was open, and it cannot be resumed, so it was not sent again",
    { fix: "Open the stream again: the Client reaches the engine again by itself." },
  );
}

/** A Client-kept deadline (`rewriteTimeoutParam: false`) resolved at call open time. */
export interface ClientDeadline {
  readonly limit: ErrorLimit & { readonly value: number };
  readonly expiresAt: number;
}

function clientDeadlineOf(deadline: HeldDeadline | undefined): ClientDeadline | undefined {
  return deadline !== undefined && !deadline.rewriteTimeoutParam
    ? { limit: deadline.limit, expiresAt: deadline.startedAt + deadline.limit.value }
    : undefined;
}

/** A call in flight: its id, which its notifications and credits name, and its answer. */
export interface OpenCall {
  readonly id: MessageId;
  readonly result: Promise<unknown>;
  /** Resolved Client-kept deadline when `options.deadline?.rewriteTimeoutParam === false`. */
  readonly clientDeadline?: ClientDeadline | undefined;
}

/**
 * Outcome of a call from `callOutcome`: preserves any reduced first-dispatched
 * explicit wire timeout (ms) alongside failures without extra allocations or
 * re-encodes on nominal dispatch (ADR 0038, 2026-12-28).
 */
export type ChannelCallOutcome =
  | { readonly ok: true; readonly value: unknown }
  | {
      readonly ok: false;
      readonly error: unknown;
      readonly firstDispatchedTimeoutMs: number | undefined;
      readonly clientDeadline: ClientDeadline | undefined;
    };

/** One transport's calls. */
export class Channel {
  /** The link calls are sent over: the first, then each one reached again. */
  #link: Link;
  /** How the Channel reaches its engine again once its link dropped; never when left out. */
  #relinking: ChannelRelinking | undefined;
  /** Whether its calls are held, from a drop until a new link is greeted. */
  #held = false;
  readonly #owner: ChannelOwner;
  readonly #waiting = new Map<MessageId, Waiting>();
  /**
   * The calls sent and not answered yet, a cancelled one included until
   * the engine answers its `$/cancel`, so they never pass its cap.
   */
  readonly #inFlight = new Set<MessageId>();
  /** The calls held back past the cap, in the order they were made. */
  readonly #queued = new Map<MessageId, Queued>();
  /** How many calls the engine keeps in flight, none until `hello`'s result names it. */
  #cap = Number.POSITIVE_INFINITY;
  /** The timeout settings `hello`'s result resolved, by key, which bound a queued call that gives no timeout of its own. */
  #settingTimeouts: ReadonlyMap<string, ErrorLimit> = new Map();
  /** The engine's requests being served, each stopped by its `$/cancel`. */
  readonly #serving = new Map<MessageId, AbortController>();
  #nextId = 0;
  #failure: GoodfetchError | undefined;
  readonly #bounds: CheckedBounds;
  /** The bytes handed to the writer that it has not written yet, and those of the calls held back. */
  #queuedWriteBytes = 0;
  /**
   * Settles once the engine's side has ended, with no new link reached,
   * and every waiting call failed.
   */
  readonly ended: Promise<void>;

  constructor(transport: Transport, owner: ChannelOwner, bounds: ChannelBounds = {}) {
    this.#bounds = boundsOf(bounds);
    this.#owner = owner;
    this.#link = linkOf(transport);
    this.ended = this.#run(this.#read(this.#link));
  }

  /**
   * Reaches the engine again through `relinking` whenever the link drops
   * from now on, sending again the calls made from now on that it says
   * may be (spec 606). Without it, the Channel ends with its link.
   */
  relinkWith(relinking: ChannelRelinking): void {
    this.#relinking = relinking;
  }

  /** Sends `method` and answers its result, or fails with its error. */
  call(method: string, params: unknown, options: ChannelCallOptions = {}): Promise<unknown> {
    try {
      return this.#openInternal(method, params, options).result;
    } catch (error) {
      return Promise.reject(error);
    }
  }

  /**
   * Sends `method` and returns its typed outcome, carrying any reduced
   * first-dispatched explicit wire timeout (ms) on failure so `run_moved`
   * redirects preserve the reduced budget (ADR 0038, 2026-12-28).
   */
  async callOutcome(
    method: string,
    params: unknown,
    options: ChannelCallOptions = {},
  ): Promise<ChannelCallOutcome> {
    let waiting: Waiting | undefined;
    try {
      const opened = this.#openInternal(method, params, options);
      waiting = opened.waiting;
      return { ok: true, value: await opened.result };
    } catch (error) {
      return {
        ok: false,
        error,
        firstDispatchedTimeoutMs: waiting?.firstDispatchedTimeoutMs,
        clientDeadline: clientDeadlineOf(waiting?.deadline),
      };
    }
  }

  /**
   * Sends `method` and answers its id at once, with its result to come:
   * a call that stays in flight while the engine streams to it, such as
   * `events.subscribe`, whose notifications `notified` hears.
   */
  open(method: string, params: unknown, options: ChannelOpenOptions = {}): OpenCall {
    const { id, result, waiting } = this.#openInternal(method, params, options);
    return { id, result, clientDeadline: clientDeadlineOf(waiting?.deadline) };
  }

  #openInternal(
    method: string,
    params: unknown,
    options: ChannelOpenOptions = {},
  ): OpenCall & { readonly waiting: Waiting | undefined } {
    const { signal } = options;
    const id = this.#nextId;
    this.#nextId += 1;
    if (signal?.aborted === true) {
      return { id, result: Promise.reject(signal.reason), waiting: undefined };
    }
    if (this.#failure !== undefined) {
      return {
        id,
        result: Promise.reject(this.#inCall(this.#failure, method)),
        waiting: undefined,
      };
    }
    // Encoded before the call waits, so params that cannot be encoded, such
    // as a BigInt, fail this call alone and leave no waiter behind.
    let request: Uint8Array;
    try {
      request = encodeMessage({ id, method, params });
    } catch (error) {
      return { id, result: Promise.reject(error), waiting: undefined };
    }
    const overloaded = this.#overloadedBy(request.length);
    if (overloaded !== undefined) {
      return { id, result: Promise.reject(overloaded), waiting: undefined };
    }
    const again = this.#againOf(id, method, request, options);
    const deadline = heldDeadline(options.deadline, this.#settingTimeouts);
    let waiting: Waiting | undefined;
    const answer = new Promise<unknown>((resolve, reject) => {
      waiting = {
        method,
        resolve,
        reject,
        notified: options.notified,
        again,
        dispatched: undefined,
        onDispatch: options.onDispatch,
        inFlightTimer: undefined,
        firstDispatchedTimeoutMs: undefined,
        deadline,
      };
      this.#waiting.set(id, waiting);
    });
    let result = answer;
    if (signal !== undefined) {
      const abort = (): void => {
        const entry = this.#waiting.get(id);
        if (entry !== undefined) {
          this.#waiting.delete(id);
          clearTimeout(entry.inFlightTimer);
          entry.inFlightTimer = undefined;
          // A queued call leaves the queue unsent; a sent one is cancelled.
          if (this.#unqueue(id) === undefined) {
            this.#send({ method: CANCEL, params: { id } });
          }
          entry.reject(signal.reason);
        }
      };
      signal.addEventListener("abort", abort, { once: true });
      result = answer.finally(() => signal.removeEventListener("abort", abort));
    }
    if (!this.#held && this.#inFlight.size < this.#cap) {
      this.#dispatch(id, request);
    } else {
      const timed =
        deadline?.own === true && deadline.rewriteTimeoutParam && isRecord(params)
          ? { method, params, deadline }
          : undefined;
      this.#enqueue(id, method, { request, timer: undefined, notes: [], timed, deadline });
    }
    if (signal === undefined) {
      return { id, result: answer, waiting };
    }
    return { id, result, waiting };
  }

  /**
   * How the call `id` of `method` is sent again on a new link: as it was,
   * or a stream with what `resume` gives; `undefined` when the Channel does
   * not reach its engine again, or the call is never sent again.
   */
  #againOf(
    id: MessageId,
    method: string,
    request: Uint8Array,
    { notified, resume, resend }: ChannelOpenOptions,
  ): (() => Resent) | undefined {
    if (resend === false || this.#relinking?.resends(method) !== true) {
      return undefined;
    }
    if (resume !== undefined) {
      return () => {
        const { params, credits } = resume();
        const notes =
          credits > 0 ? [encodeMessage({ method: "$/credit", params: { id, credits } })] : [];
        return { request: encodeMessage({ id, method, params }), notes };
      };
    }
    return notified === undefined
      ? () => ({ request: this.#waiting.get(id)?.dispatched ?? request, notes: [] })
      : undefined;
  }

  /**
   * Sends `method` over a new link ahead of every call held, as its
   * greeting does: never queued, and never sent again.
   */
  async #ahead(method: string, params: unknown): Promise<unknown> {
    const id = this.#nextId;
    this.#nextId += 1;
    const request = encodeMessage({ id, method, params });
    const answer = new Promise<unknown>((resolve, reject) => {
      this.#waiting.set(id, {
        method,
        resolve,
        reject,
        notified: undefined,
        again: undefined,
        dispatched: undefined,
        onDispatch: undefined,
        inFlightTimer: undefined,
        firstDispatchedTimeoutMs: undefined,
        deadline: undefined,
      });
    });
    this.#dispatch(id, request);
    return answer;
  }

  /**
   * Keeps at most `max` calls in flight from now on, the cap the engine's
   * `hello` result advertises, queueing the rest (issue 2529).
   */
  capCallsInFlight(max: number): void {
    this.#cap = max;
    this.#drain();
  }

  /**
   * Bounds each call queued from now on that gives no timeout of its own
   * by its setting's among `limits`, the timeout settings the engine's
   * `hello` result resolved (ADR 0038; issue 3193).
   */
  boundByTimeoutSettings(limits: readonly ErrorLimit[]): void {
    this.#settingTimeouts = new Map(limits.map((limit) => [limit.key, limit]));
  }

  /** The timeout setting `key` resolved by the engine's `hello` result, if any. */
  timeoutSetting(key: string): ErrorLimit | undefined {
    return this.#settingTimeouts.get(key);
  }

  /** Sends the call `id`, which holds a place in flight until it is answered. */
  #dispatch(id: MessageId, request: Uint8Array): void {
    const waiting = this.#waiting.get(id);
    if (waiting !== undefined) {
      waiting.dispatched = request;
      waiting.onDispatch?.();
      const { deadline } = waiting;
      if (deadline !== undefined && !deadline.rewriteTimeoutParam) {
        const left = Math.max(0, deadline.startedAt + deadline.limit.value - Date.now());
        waiting.inFlightTimer = setTimeout(
          () => {
            const current = this.#waiting.get(id);
            if (current === undefined) {
              return;
            }
            this.#waiting.delete(id);
            current.inFlightTimer = undefined;
            this.#send({ method: CANCEL, params: { id } });
            const exceeded = new DeadlineExceededError(
              `the call waited ${deadline.limit.value} ms after dispatch without an answer`,
              {
                code: "deadline_exceeded",
                group: "deadline_exceeded",
                retryable: true,
                fix: "Inspect the Run through authorized reads before trying again.",
                limit: deadline.limit,
                details: { elapsed: Math.max(0, Date.now() - deadline.startedAt) },
              },
            );
            current.reject(this.#inCall(exceeded, current.method));
          },
          Math.min(left, LONGEST_TIMER),
        );
      }
    }
    this.#inFlight.add(id);
    this.#write(request);
  }

  /**
   * Holds the call `id` back, last, until a place frees and no call is
   * held, failing it with `deadline_exceeded` once its own timeout passes
   * first. Its bytes and its notes' count as waiting to be written.
   */
  #enqueue(id: MessageId, method: string, queued: Queued): void {
    this.#queuedWriteBytes += queued.notes.reduce(
      (bytes, note) => bytes + note.length,
      queued.request.length,
    );
    this.#queued.set(id, queued);
    const { deadline } = queued;
    if (deadline !== undefined) {
      this.#arm(queued, deadline.startedAt + deadline.limit.value, () => {
        this.#expire(id, method, deadline);
      });
    }
  }

  /**
   * Arms `queued`'s timer to `expire` it at `expiresAt`, in steps no longer
   * than a timer keeps.
   */
  #arm(queued: Queued, expiresAt: number, expire: () => void): void {
    const left = expiresAt - Date.now();
    queued.timer = setTimeout(
      () => {
        if (left > LONGEST_TIMER) {
          this.#arm(queued, expiresAt, expire);
        } else {
          expire();
        }
      },
      Math.min(Math.max(left, 0), LONGEST_TIMER),
    );
  }

  /** Takes the call `id` out of the queue: what was queued, if it was. */
  #unqueue(id: MessageId): Queued | undefined {
    const queued = this.#queued.get(id);
    if (queued === undefined) {
      return undefined;
    }
    this.#queued.delete(id);
    clearTimeout(queued.timer);
    this.#queuedWriteBytes -= queued.notes.reduce(
      (bytes, note) => bytes + note.length,
      queued.request.length,
    );
    return queued;
  }

  /**
   * Fails the queued call `id`, never sent on the link it waits for, once
   * its own `deadline` passed: what it waited for is a new link's greeting
   * while calls are held, and a place among the calls in flight otherwise.
   */
  #expire(id: MessageId, method: string, { limit, startedAt }: HeldDeadline): void {
    const waiting = this.#waiting.get(id);
    if (this.#unqueue(id) === undefined || waiting === undefined) {
      return;
    }
    this.#waiting.delete(id);
    const given = limit;
    const exceeded = this.#held
      ? phaseExceeded(
          `the call waited ${limit.value} ms, its \`${limit.key}\`, while the Client reached the engine again after the link dropped, so it was not sent`,
          "Give the call a longer `timeout`, or make it again once the engine is reached.",
          given,
          startedAt,
          "hello",
        )
      : phaseExceeded(
          `the call waited ${limit.value} ms, its \`${limit.key}\`, for a place among the engine's calls in flight, so it was not sent`,
          "Make fewer calls at once on this Connection, or give the call a longer `timeout`.",
          given,
          startedAt,
          "calls_in_flight",
        );
    waiting.reject(this.#inCall(exceeded, method));
  }

  /** Sends queued calls, in the order they were made, while places are free and no call is held. */
  #drain(): void {
    while (!this.#held && this.#inFlight.size < this.#cap) {
      const next = this.#queued.entries().next();
      if (next.done === true) {
        return;
      }
      const [id, { request, notes, timed, deadline }] = next.value;
      if (deadline !== undefined && isExpired(deadline)) {
        const waiting = this.#waiting.get(id);
        if (waiting !== undefined) {
          this.#expire(id, waiting.method, deadline);
        } else {
          this.#unqueue(id);
        }
        continue;
      }
      this.#unqueue(id);
      let frame = request;
      if (timed !== undefined) {
        const reduced = reducedTimeLeftMs(timed.deadline);
        if (reduced !== undefined) {
          frame = withTimeLeft(id, timed, reduced);
          const waiting = this.#waiting.get(id);
          if (waiting !== undefined) {
            waiting.firstDispatchedTimeoutMs = reduced;
          }
        }
      }
      this.#dispatch(id, frame);
      for (const note of notes) {
        this.#write(note);
      }
    }
  }

  /**
   * Fails every held call whose deadline has already elapsed while `#held` is
   * still `true`, so late timers during reconnect fail with `waited_for: "hello"`
   * instead of dispatching on the new link.
   */
  #expireLateHeld(): void {
    for (const [id, { deadline }] of this.#queued) {
      if (deadline !== undefined && isExpired(deadline)) {
        const waiting = this.#waiting.get(id);
        if (waiting !== undefined) {
          this.#expire(id, waiting.method, deadline);
        } else {
          this.#unqueue(id);
        }
      }
    }
  }

  /**
   * Sends the notification `method`, such as `$/credit`. One that names a
   * queued call waits to follow it, since the engine drops a notification
   * for a call it has not received; while calls are held, one naming no
   * held call is dropped, as its link is.
   */
  notify(method: string, params: unknown): void {
    if (this.#failure !== undefined) {
      return;
    }
    const id = namedId(params);
    const queued = id === undefined ? undefined : this.#queued.get(id);
    if (queued === undefined) {
      if (!this.#held) {
        this.#send({ method, params });
      }
      return;
    }
    const note = encodeMessage({ method, params });
    this.#queuedWriteBytes += note.length;
    queued.notes.push(note);
  }

  /**
   * Fails every waiting call with its copy of `error`, sending each sent
   * one its `$/cancel`; a queued one is never sent.
   */
  cancelAll(error: GoodfetchError): void {
    for (const [id, waiting] of this.#waiting) {
      clearTimeout(waiting.inFlightTimer);
      waiting.inFlightTimer = undefined;
      if (this.#unqueue(id) === undefined) {
        this.#send({ method: CANCEL, params: { id } });
      }
      waiting.reject(this.#inCall(error, waiting.method));
    }
    this.#waiting.clear();
  }

  /** Ends the Client's side; the engine's ends when the engine stops. */
  async close(): Promise<void> {
    try {
      await this.#link.writer.close();
    } catch {
      // The engine's side already ended, which `ended` reports.
    }
  }

  /**
   * The error a new call of `length` bytes is refused with, when a bound is
   * reached. Notifications are never refused: each belongs to a call
   * already counted, and a `$/cancel` is what frees one.
   *
   * Counts both bytes pending in `writable`/queue and unsent bytes buffered by
   * the active transport (`bufferedBytes`, such as `WebSocket.bufferedAmount`).
   * Single-message-when-queue-empty contract: `queued > 0` lets a single
   * message larger than `maxQueuedWriteBytes` proceed when nothing is waiting
   * or buffered, preventing deadlock under a small configured bound.
   */
  #overloadedBy(length: number): ConnectionOverloadedError | undefined {
    const { maxPendingCalls, maxQueuedWriteBytes } = this.#bounds;
    if (this.#waiting.size >= maxPendingCalls) {
      return new ConnectionOverloadedError(
        `the Connection already holds ${this.#waiting.size} calls waiting for their answer, sent or queued, its bound, so this call was not sent`,
        {
          fix: `Wait for earlier calls to end, or raise \`${PENDING_CALLS.spelled}\` in connect()'s settings.`,
          details: { bound: "pending_calls", value: maxPendingCalls },
        },
      );
    }
    const buffered = this.#held ? 0 : (this.#link.bufferedBytes?.() ?? 0);
    const queued = this.#queuedWriteBytes + buffered;
    if (queued > 0 && queued + length > maxQueuedWriteBytes) {
      return new ConnectionOverloadedError(
        `the Connection already holds ${queued} bytes waiting to be written to the engine, and this call's ${length} would pass its bound of ${maxQueuedWriteBytes}, so it was not sent`,
        {
          fix: `Wait for the engine to read earlier calls, or raise \`${QUEUED_WRITE_BYTES.spelled}\` in connect()'s settings.`,
          details: { bound: "queued_write_bytes", value: maxQueuedWriteBytes },
        },
      );
    }
    return undefined;
  }

  /**
   * Ends the Client's side without waiting for what is still to be written,
   * which is dropped, and stops reading the engine's bytes, so `ended`
   * settles though the engine's side never ends them.
   */
  abandon(): void {
    const link = this.#link;
    // A transport that fails to drop its writes ends as one that rejected one.
    void link.writer.abort().catch((cause: unknown) => {
      link.writeFailure ??= { cause };
    });
    void this.#stopReading(link, undefined);
  }

  /**
   * Stops reading `link`'s bytes, once, for `reason`: answers the cause
   * when the transport failed to stop them, which `ended` reports.
   */
  #stopReading(link: Link, reason: unknown): Promise<{ readonly cause: unknown } | undefined> {
    link.readingStopped ??= link.reader.cancel(reason).then(
      () => undefined,
      (cause: unknown) => ({ cause }),
    );
    return link.readingStopped;
  }

  #send(message: Readonly<Record<string, unknown>>): void {
    this.#write(encodeMessage(message));
  }

  #write(bytes: Uint8Array): void {
    const link = this.#link;
    const before = link.bufferedBytes?.() ?? 0;
    this.#queuedWriteBytes += bytes.length;
    const writing = link.writer.write(bytes);
    // If the sink synchronously handed bytes to the underlying transport
    // (such as `WebSocket.send` increasing `socket.bufferedAmount`), those
    // bytes are already accounted for by `bufferedBytes()` until `writing`
    // settles, so deduct them here to avoid double-counting.
    const after = link.bufferedBytes?.() ?? 0;
    const handed = Math.min(bytes.length, Math.max(0, after - before));
    this.#queuedWriteBytes -= handed;
    const pending = bytes.length - handed;
    void writing.then(
      () => {
        this.#queuedWriteBytes -= pending;
        return undefined;
      },
      (cause: unknown) => {
        this.#queuedWriteBytes -= pending;
        // The engine's bytes to read may stay open for ever after a rejected
        // write, so the write ends the link itself: reading stops, and its
        // end reports the first rejection's cause.
        link.writeFailure ??= { cause };
        void this.#stopReading(link, cause);
      },
    );
  }

  /** Reads `link` until the engine's side of it ends: how it ended. */
  async #read(link: Link): Promise<TransportEnd> {
    let end: TransportEnd = { kind: "ended" };
    const decoder = new LineDecoder();
    try {
      for (;;) {
        const { done, value } = await link.reader.read();
        if (done) {
          break;
        }
        const keepReading = decoder.push(value, (line) => {
          if (line.kind === "invalid") {
            end = { kind: "invalid", line: line.line };
            return false;
          }
          this.#receive(line.message);
          return true;
        });
        if (!keepReading) {
          break;
        }
      }
    } catch (cause) {
      end = { kind: "failed", cause };
    }
    // Whatever ended the reading, the engine's bytes are let go of: a line
    // that is no message leaves them open otherwise.
    const unstopped = await this.#stopReading(link, undefined);
    if (end.kind === "ended" && link.writeFailure !== undefined) {
      return { kind: "write_failed", cause: link.writeFailure.cause };
    }
    if (end.kind === "ended" && unstopped !== undefined) {
      return { kind: "failed", cause: unstopped.cause };
    }
    return end;
  }

  /**
   * Reads each link in turn, `reading` the first: once one drops, reaches
   * the engine again when the Channel does, until none is reached or the
   * Connection closes, then fails every waiting call.
   */
  async #run(first: Promise<TransportEnd>): Promise<void> {
    let reading: Promise<TransportEnd> | undefined = first;
    while (reading !== undefined) {
      const end: TransportEnd = await reading;
      const relinking = this.#relinking;
      // A line that is no message is the engine's fault, which another link would not mend.
      if (relinking === undefined || end.kind === "invalid" || relinking.signal.aborted) {
        this.#end(await this.#owner.ended(end));
        return;
      }
      this.#dropped();
      reading = (await this.#relink(relinking, end))?.reading;
    }
  }

  /**
   * Reaches the engine again after the link ended with `end`, waiting the
   * backoff before each attempt: the new link's reading, its held calls
   * sent; `undefined` once the Channel ended instead.
   */
  async #relink(
    relinking: ChannelRelinking,
    end: TransportEnd,
  ): Promise<{ readonly reading: Promise<TransportEnd> } | undefined> {
    const droppedAt = Date.now();
    let cause = causeOf(end);
    for (let made = 0; ; made += 1) {
      const delay = reconnectDelay(made, Date.now() - droppedAt, relinking.within);
      if (delay === undefined) {
        this.#end(relinking.gaveUp(cause));
        return undefined;
      }
      if (!(await waited(delay, relinking.signal))) {
        this.#end(await this.#owner.ended(end));
        return undefined;
      }
      const left = relinking.within === null ? null : relinking.within - (Date.now() - droppedAt);
      const attempt = await this.#attempt(relinking, left);
      switch (attempt.kind) {
        case "greeted":
          this.#expireLateHeld();
          this.#held = false;
          this.#drain();
          return { reading: attempt.reading };
        case "refused":
          this.#end(attempt.failure);
          return undefined;
        case "invalid":
          this.#end(await this.#owner.ended(attempt.end));
          return undefined;
        case "failed":
          cause = attempt.cause;
          break;
        default: {
          const unknown: never = attempt;
          return unknown;
        }
      }
    }
  }

  /**
   * Holds every call from now on, once the link dropped: sends again by its
   * id, first, each call in flight that may be, and fails every other one
   * with `connection_lost`; what serves the engine's requests stops.
   */
  #dropped(): void {
    this.#held = true;
    const earlier = new Map(this.#queued);
    this.#queued.clear();
    for (const [id, waiting] of this.#waiting) {
      if (earlier.has(id)) {
        continue;
      }
      const again = waiting.again?.();
      clearTimeout(waiting.inFlightTimer);
      waiting.inFlightTimer = undefined;
      if (again === undefined) {
        this.#waiting.delete(id);
        const lost = waiting.notified === undefined ? lostCall() : lostStream();
        waiting.reject(this.#inCall(lost, waiting.method));
      } else {
        const deadline =
          waiting.deadline === undefined
            ? undefined
            : waiting.deadline.own
              ? waiting.deadline
              : { ...waiting.deadline, startedAt: Date.now() };
        const queued: Queued = {
          request: again.request,
          timer: undefined,
          notes: again.notes,
          deadline,
        };
        this.#enqueue(id, waiting.method, queued);
      }
    }
    // The calls queued before the drop follow, their timers still running.
    for (const [id, queued] of earlier) {
      this.#queued.set(id, queued);
    }
    // A call cancelled and not answered yet holds no place on the new link.
    this.#inFlight.clear();
    for (const serving of this.#serving.values()) {
      serving.abort(lostCall());
    }
    this.#serving.clear();
  }

  /**
   * Opens a new link through `relinking` and greets it, given up once
   * `left` milliseconds pass, when bounded, or the Connection closes. A
   * link that is not greeted is let go of, and the calls it carried fail.
   */
  async #attempt(relinking: ChannelRelinking, left: number | null): Promise<Attempt> {
    const attempt = new AbortController();
    const { signal } = attempt;
    const close = (): void => attempt.abort(relinking.signal.reason);
    relinking.signal.addEventListener("abort", close, { once: true });
    const timer =
      left === null
        ? undefined
        : setTimeout(
            () =>
              attempt.abort(new Error(`${TIMEOUT_CONNECT} passed while reaching the engine again`)),
            Math.min(left, LONGEST_TIMER),
          );
    let stopAbort: (() => void) | undefined;
    try {
      let transport: Transport;
      try {
        transport = await relinking.reopen(signal);
      } catch (cause) {
        return { kind: "failed", cause };
      }
      const link = linkOf(transport);
      this.#link = link;
      const reading = this.#read(link);
      const aborted = new Promise<Attempt>((resolve) => {
        const onAbort = (): void => resolve({ kind: "failed", cause: signal.reason });
        if (signal.aborted) {
          onAbort();
          return;
        }
        signal.addEventListener("abort", onAbort, { once: true });
        stopAbort = () => {
          signal.removeEventListener("abort", onAbort);
          resolve({ kind: "failed", cause: undefined });
        };
      });
      const outcome = await Promise.race<Attempt>([
        relinking
          .greet((method, params) => this.#ahead(method, params))
          .then(
            () => ({ kind: "greeted", reading }),
            (error: unknown) => ({
              kind: "refused",
              failure: error instanceof GoodfetchError ? error : relinking.gaveUp(error),
            }),
          ),
        reading.then((end) =>
          end.kind === "invalid"
            ? { kind: "invalid", end }
            : { kind: "failed", cause: causeOf(end) },
        ),
        aborted,
      ]);
      if (outcome.kind !== "greeted") {
        this.abandon();
        this.#dropped();
      }
      return outcome;
    } finally {
      stopAbort?.();
      clearTimeout(timer);
      relinking.signal.removeEventListener("abort", close);
    }
  }

  /** Fails every waiting call with its copy of `failure`, and every later one. */
  #end(failure: GoodfetchError): void {
    this.#failure = failure;
    for (const [id, waiting] of this.#waiting) {
      clearTimeout(waiting.inFlightTimer);
      waiting.inFlightTimer = undefined;
      this.#unqueue(id);
      waiting.reject(this.#inCall(failure, waiting.method));
    }
    this.#waiting.clear();
    this.#inFlight.clear();
    // No answer reaches the engine any more: what serves its requests stops.
    for (const serving of this.#serving.values()) {
      serving.abort(failure);
    }
    this.#serving.clear();
  }

  /**
   * Serves the engine's request `id` through the owner, and replies with
   * its answer, unless the engine cancelled it first. A method the owner
   * does not serve is answered as JSON-RPC's unknown method, so the engine
   * never waits on it.
   */
  #serve(id: MessageId, method: string, params: unknown): void {
    const serving = new AbortController();
    const served = this.#owner.serve?.(method, params, serving.signal);
    if (served === undefined) {
      this.#send({ id, error: { code: -32601, message: `this Client serves no \`${method}\`` } });
      return;
    }
    this.#serving.set(id, serving);
    void served.then(
      (result: unknown) => this.#answerServed(id, serving, { id, result }),
      (error: unknown) => this.#answerServed(id, serving, { id, error: replyOfError(error) }),
    );
  }

  /** Sends a served request's answer, unless it was cancelled or the transport ended first. */
  #answerServed(
    id: MessageId,
    serving: AbortController,
    answer: Readonly<Record<string, unknown>>,
  ): void {
    if (this.#serving.get(id) !== serving) {
      return;
    }
    this.#serving.delete(id);
    this.#send(answer);
  }

  /** `error`, which the runtime raised, as the call `method` fails with it. */
  #inCall(error: GoodfetchError, method: string): GoodfetchError {
    return inCall(error, method, this.#owner.operationNames);
  }

  /**
   * Stops the served request the engine cancelled, and answers it `call_cancelled` (ADR 0038).
   * The engine cancels through `$/cancel` as the requesting Client, so `by` is `client` (ADR 0113).
   */
  #cancelServed(id: MessageId): void {
    const serving = this.#serving.get(id);
    if (serving === undefined) {
      return;
    }
    this.#serving.delete(id);
    const cancelled = new CallCancelledError("the engine cancelled its request", {
      details: { by: "client" },
    });
    serving.abort(cancelled);
    this.#send({ id, error: replyOfError(cancelled) });
  }

  #receive(message: Message): void {
    switch (message.kind) {
      case "result":
      case "error": {
        // Only a sent call is answered: a queued one keeps its place.
        if (message.id === null || !this.#inFlight.delete(message.id)) {
          return;
        }
        const waiting = this.#waiting.get(message.id);
        this.#waiting.delete(message.id);
        if (waiting !== undefined) {
          clearTimeout(waiting.inFlightTimer);
          waiting.inFlightTimer = undefined;
        }
        if (message.kind === "result") {
          waiting?.resolve(message.result);
        } else {
          waiting?.reject(this.#owner.failure(message.error));
        }
        this.#drain();
        return;
      }
      case "request":
        this.#serve(message.id, message.method, message.params);
        return;
      case "notification": {
        const params = message.params;
        const id = namedId(params);
        if (id === undefined) {
          this.#owner.notified?.(message.method, params);
          return;
        }
        // The engine's `$/cancel` names a request of its own, whose ids are
        // counted apart from the Client's calls.
        if (message.method === CANCEL) {
          this.#cancelServed(id);
          return;
        }
        this.#waiting.get(id)?.notified?.(message.method, params);
        return;
      }
      default: {
        const unknown: never = message;
        return unknown;
      }
    }
  }
}

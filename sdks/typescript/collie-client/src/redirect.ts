// Single-hop `run_moved` redirect orchestration for RPC calls and generic
// streams on a `ClientConnection` (ADRs 0038 and 0055). Opens a temporary
// WebSocket channel to the owning Group member's `advertise_url`, greets it
// within the tighter of `timeout.connect` and the call's remaining budget,
// replays the call or stream once, and closes the temporary channel when done.
import type { CallOptions } from "./caller.ts";
import { errorOfReply, type ErrorClasses } from "./errors.ts";
import { isRecord, type MessageId } from "./framing.ts";
import { runtimeMessage, type ErrorLimit, type OperationNames } from "./goodfetch-error.ts";
import { WEBSOCKET_SUBPROTOCOL } from "./generated/connection.ts";
import {
  ClosedError,
  DaemonUnreachableError,
  DeadlineExceededError,
  type HelloResult,
} from "./generated/index.ts";
import { collieWire, type CollieWireType } from "./generated/wire.ts";
import { logEngineEvent, type Logger } from "./logger.ts";
import { TIMEOUT_CONNECT } from "./project-file.ts";
import { normalizeRedirectUrl } from "./remote-address.ts";
import {
  Channel,
  phaseExceeded,
  type ChannelBounds,
  type ChannelOpenOptions,
  type ClientDeadline,
} from "./rpc.ts";
import { runMovedAdvertiseUrl, type RedirectedEventsChannel, type Stream } from "./stream.ts";
import { openWebSocket } from "./websocket-transport.ts";
import { fromWire } from "./wire.ts";

const LOG = "$/log";
const CONNECT_AGAIN = "Connect again: a closed Connection never reopens.";

/** How long opening a Connection waits for `hello`'s answer, and the setting that says so. */
export interface ConnectLimit {
  readonly value: number;
  readonly limit: ErrorLimit;
}

/** Host hooks supplied by `ClientConnection` when opening a temporary redirected channel. */
export interface RedirectChannelHost {
  readonly connect: ConnectLimit | null;
  readonly errorClasses: ErrorClasses;
  readonly operationNames: OperationNames;
  readonly bounds?: ChannelBounds | undefined;
  readonly logger: Logger | undefined;
  serve(method: string, params: unknown, signal: AbortSignal): Promise<unknown> | undefined;
  helloParams(): unknown;
  assertProtocolVersion(answer: unknown): void;
}

/** Callback opening a temporary redirected channel to `advertiseUrl`. */
export type RedirectChannelOpener = (
  advertiseUrl: string,
  options: CallOptions,
  originalError: unknown,
  callBudgetMs?: number,
  callLimit?: ErrorLimit,
) => Promise<RedirectedEventsChannel>;

/**
 * Opens a temporary WebSocket channel to `advertiseUrl`, completes `hello`
 * bounded by the tighter of `timeout.connect` and the call's budget
 * (reduced `firstDispatchedTimeoutMs`, remaining Client-kept budget, or
 * explicit deadline), and checks protocol compatibility on the redirected
 * `hello` reply (ADR 0038, ADR 0055).
 */
export async function openRedirectChannel(
  host: RedirectChannelHost,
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
  const connect = host.connect;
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
        failure: (error) => errorOfReply(error, host.errorClasses),
        operationNames: host.operationNames,
        serve: (method, reqParams, signal) => host.serve(method, reqParams, signal),
        notified: (method, reqParams) => {
          if (method === LOG) {
            logEngineEvent(host.logger, reqParams);
          }
        },
      },
      host.bounds,
    );
    let engineInstance: string | undefined;
    try {
      const answer = await channel.call("hello", host.helloParams(), {
        signal: handshakeSignal,
      });
      host.assertProtocolVersion(answer);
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
export async function followRunMovedCall(
  openRedirect: RedirectChannelOpener,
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
      ? remainingClientBudget(operation, clientDeadline)
      : firstDispatchedTimeoutMs;
  const redirected = await openRedirect(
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
      remainingAfter = remainingClientBudget(operation, clientDeadline);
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

/**
 * Opens a streamed RPC call on `channel` and follows `run_moved` once before
 * any item arrives, replaying buffered credits and remapped notifications onto
 * the temporary redirected channel (ADR 0055).
 */
export function openRedirectableStream(
  channel: Channel,
  openRedirect: RedirectChannelOpener,
  closingSignal: AbortSignal,
  method: string,
  params: unknown,
  options: ChannelOpenOptions,
): Stream {
  const streamSignal =
    options.signal === undefined ? closingSignal : AbortSignal.any([options.signal, closingSignal]);
  let receivedAny = false;
  const wrappedNotified =
    options.notified === undefined
      ? undefined
      : (noteMethod: string, noteParams: unknown): void => {
          receivedAny = true;
          options.notified?.(noteMethod, noteParams);
        };
  const initial = channel.open(method, params, {
    ...options,
    notified: wrappedNotified,
  });
  let activeChannel: Channel = channel;
  let activeId: MessageId = initial.id;
  let redirecting = false;
  let grantedBeforeRedirect = 0;
  let pendingGrants = 0;
  const pendingNotes: Array<{ readonly method: string; readonly params: unknown }> = [];

  const remapParams = (noteParams: unknown): unknown => {
    if (activeChannel !== channel && isRecord(noteParams) && noteParams["id"] === initial.id) {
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
      clientDeadline === undefined ? undefined : remainingClientBudget(method, clientDeadline);
    redirecting = true;
    let redirected: RedirectedEventsChannel;
    try {
      redirected = await openRedirect(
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
        const remainingAfter = remainingClientBudget(method, clientDeadline);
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
      if (!receivedAny && activeChannel === channel) {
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

function remainingClientBudget(operation: string, deadline: ClientDeadline): number {
  const remaining = deadline.expiresAt - Date.now();
  if (remaining <= 0) {
    throw clientDeadlineExceeded(operation, deadline);
  }
  return Math.max(1, Math.ceil(remaining));
}

function clientDeadlineExceeded(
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

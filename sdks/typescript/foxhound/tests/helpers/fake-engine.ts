// Test-only in-memory JSON-RPC fake engine, PlayedEngine helpers, and loopback
// WebSocket peer shared by Foxhound unit tests (excluded from `dist/` and
// package exports by `tsconfig.json`).
import type { Transport } from "@goodfetch/collie-client/runtime";
import type { PlayedMessage } from "@goodfetch/test-support";
import { expect } from "vitest";
import { ClientConnection, type Reached } from "../../../collie-client/src/client-connection.ts";
import { FileWriteFailedError, PathNotWritableError } from "../../../collie-client/src/index.ts";
import { collieErrorClasses } from "../../../collie-client/src/generated/errors.ts";
import { collieOperationNames } from "../../../collie-client/src/generated/operations.ts";
import type { PlayedEngine } from "../../../collie-client/tests/helpers/played-engine.ts";
import { startWsPeer } from "../../../collie-client/tests/helpers/ws-peer.ts";

export interface RecordedCall {
  readonly method: string;
  readonly id: unknown;
  readonly params: unknown;
}

export type FakeReply =
  | { readonly result: unknown; readonly after?: (() => void) | undefined }
  | { readonly error: unknown; readonly after?: (() => void) | undefined }
  | { readonly hold: true };

export interface FakeEngineContext {
  readonly send: (message: Record<string, unknown>) => void;
  readonly close: () => void;
}

export interface FakeFoxhoundEngineOptions {
  /** Extra fields merged into the default Foxhound `hello` response. */
  readonly helloResult?: Readonly<Record<string, unknown>> | undefined;
  /** Record every sent/received JSON-RPC message into `messages` for `protocolCounts`. */
  readonly recordMessages?: boolean | undefined;
  /** Record notifications (messages without `id`) in `calls`. */
  readonly recordNotifications?: boolean | undefined;
  /** Predicate selecting which non-handshake methods are pushed to `calls`. */
  readonly filterRecorded?: ((method: string) => boolean) | undefined;
  /** Close the readable stream automatically on `bye` (default `true`). */
  readonly closeOnBye?: boolean | undefined;
  /** Handle a client JSON-RPC request or notification after `hello`/`bye`. */
  readonly onRequest?:
    | ((call: RecordedCall, ctx: FakeEngineContext) => FakeReply | undefined)
    | undefined;
  /** Handle a client reply to a server-initiated JSON-RPC request. */
  readonly onReply?: ((reply: Record<string, unknown>, ctx: FakeEngineContext) => void) | undefined;
}

export interface FakeFoxhoundEngine {
  readonly transport: Transport;
  readonly calls: readonly RecordedCall[];
  readonly messages: readonly PlayedMessage[];
  readonly send: (message: Record<string, unknown>) => void;
  readonly close: () => void;
}

const DEFAULT_FOXHOUND_HELLO: Readonly<Record<string, unknown>> = {
  protocol_version: "0.1",
  product: "foxhound",
  product_version: "0.0.0",
  engine_instance: "01J0000000000000000000000",
  resolved_settings: [],
};

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

/**
 * In-memory NDJSON JSON-RPC fake Foxhound engine over a `Transport`.
 * Auto-answers `hello` and `bye`; delegates all other requests to `onRequest`
 * and client replies to `onReply`.
 */
export function createFakeFoxhoundEngine(
  options: FakeFoxhoundEngineOptions = {},
): FakeFoxhoundEngine {
  const encoder = new TextEncoder();
  const decoder = new TextDecoder();
  const calls: RecordedCall[] = [];
  const messages: PlayedMessage[] = [];
  const closeOnBye = options.closeOnBye ?? true;
  let controller: ReadableStreamDefaultController<Uint8Array> | undefined;
  let closed = false;
  let buffer = "";

  const send = (message: Record<string, unknown>): void => {
    if (closed) return;
    if (options.recordMessages) {
      messages.push({ from: "engine", message });
    }
    controller?.enqueue(encoder.encode(`${JSON.stringify(message)}\n`));
  };

  const close = (): void => {
    if (closed) return;
    closed = true;
    try {
      controller?.close();
    } catch {
      // Stream already closed by reader cancel.
    }
  };

  const ctx: FakeEngineContext = { send, close };

  const readable = new ReadableStream<Uint8Array>({
    start(ctrl) {
      controller = ctrl;
    },
    cancel() {
      closed = true;
    },
  });

  const handleLine = (line: string): void => {
    if (line.trim() === "") return;
    const parsed: unknown = JSON.parse(line);
    if (!isRecord(parsed)) return;
    if (options.recordMessages) {
      messages.push({ from: "client", message: parsed });
    }

    const method = parsed["method"];
    const id = parsed["id"];
    if (typeof method !== "string") {
      options.onReply?.(parsed, ctx);
      return;
    }

    if (method === "hello") {
      send({
        jsonrpc: "2.0",
        id,
        result: { ...DEFAULT_FOXHOUND_HELLO, ...options.helloResult },
      });
      return;
    }
    if (method === "bye") {
      if (id !== undefined) {
        send({ jsonrpc: "2.0", id, result: {} });
      }
      if (closeOnBye) {
        close();
      }
      return;
    }

    const call: RecordedCall = { method, id, params: parsed["params"] };
    const shouldRecord =
      (id !== undefined || options.recordNotifications === true) &&
      (options.filterRecorded === undefined || options.filterRecorded(method));
    if (shouldRecord) {
      calls.push(call);
    }

    const reply = options.onRequest?.(call, ctx);
    if (id === undefined) return;
    if (reply === undefined) {
      send({ jsonrpc: "2.0", id, result: {} });
      return;
    }
    if ("hold" in reply) return;
    if ("error" in reply) {
      send({ jsonrpc: "2.0", id, error: reply.error });
    } else {
      send({ jsonrpc: "2.0", id, result: reply.result });
    }
    reply.after?.();
  };

  const writable = new WritableStream<Uint8Array>({
    write(chunk) {
      buffer += decoder.decode(chunk, { stream: true });
      for (;;) {
        const newline = buffer.indexOf("\n");
        if (newline < 0) break;
        const line = buffer.slice(0, newline);
        buffer = buffer.slice(newline + 1);
        handleLine(line);
      }
    },
    close,
    abort: close,
  });

  return {
    transport: { readable, writable },
    calls,
    messages,
    send,
    close,
  };
}

/** Convenience fake engine that records and handles a single JSON-RPC method. */
export function createMethodFakeEngine(
  targetMethod: string,
  handler: (params: unknown) => { readonly result: unknown } | { readonly error: unknown },
): {
  readonly transport: Transport;
  readonly calls: readonly { readonly method: string; readonly params: unknown }[];
} {
  const calls: { readonly method: string; readonly params: unknown }[] = [];
  const fake = createFakeFoxhoundEngine({
    onRequest: ({ method, params }) => {
      if (method !== targetMethod) return undefined;
      calls.push({ method, params });
      return handler(params);
    },
  });
  return { transport: fake.transport, calls };
}

/** Answers Foxhound's `hello` handshake on a `PlayedEngine`. */
export async function answerFoxhoundHello(
  engine: PlayedEngine,
  overrides: Readonly<Record<string, unknown>> = {},
): Promise<void> {
  const hello = await engine.next();
  expect(hello["method"]).toBe("hello");
  engine.send({
    jsonrpc: "2.0",
    id: hello["id"],
    result: {
      protocol_version: "0.1",
      product: "foxhound",
      product_version: "0.0.0",
      engine_instance: "0123456789abcdef",
      ...overrides,
    },
  });
}

/** Opens a `ClientConnection` configured for Foxhound over `PlayedEngine` and answers `hello`. */
export async function openFoxhoundClient(
  engine: PlayedEngine,
  reached: Reached,
): Promise<ClientConnection> {
  const opening = ClientConnection.open({
    transport: engine.transport,
    reached,
    needs: "foxhound",
    errorClasses: collieErrorClasses,
    operationNames: collieOperationNames,
  });
  await answerFoxhoundHello(engine, { product_version: "0.1.0" });
  return opening;
}

/** Asserts the post-switch folder-sync EACCES error contract shared by `Export` and `StaticExport`. */
export function expectPostSwitchPermissionDenied(caught: unknown, target: string): void {
  expect(caught).toBeInstanceOf(FileWriteFailedError);
  expect(caught).not.toBeInstanceOf(PathNotWritableError);
  expect(caught).toMatchObject({
    code: "file_write_failed",
    retryable: false,
    details: {
      reason: "permission_denied",
      os_code: "EACCES",
      path: target,
      side: "program",
      replaced: true,
      durability: "uncertain",
    },
    typedDetails: {
      reason: "permission_denied",
      osCode: "EACCES",
      path: target,
      side: "program",
      replaced: true,
      durability: "uncertain",
    },
  });
}

export interface FoxhoundWsPeer {
  readonly url: string;
  readonly calls: readonly { readonly method: string; readonly params: unknown }[];
  readonly close: () => Promise<void>;
}

/**
 * Starts a loopback RFC 6455 WebSocket peer speaking Foxhound's `hello`/`bye`
 * handshake, delegating all other requests to `onCall`.
 */
export async function startFoxhoundWsPeer(
  onCall?: (
    method: string,
    params: unknown,
    id: unknown,
    sendNotification: (method: string, params: unknown) => void,
  ) => { readonly result: unknown } | { readonly error: unknown },
  helloOverrides: Readonly<Record<string, unknown>> = {},
): Promise<FoxhoundWsPeer> {
  const calls: { readonly method: string; readonly params: unknown }[] = [];
  const peer = await startWsPeer((message, send) => {
    if (!("id" in message)) return;
    const id = message["id"];
    const method = typeof message["method"] === "string" ? message["method"] : "";
    const params = message["params"];
    if (method === "hello") {
      send({
        id,
        result: { ...DEFAULT_FOXHOUND_HELLO, ...helloOverrides },
      });
      return;
    }
    if (method === "bye") {
      send({ id, result: {} });
      return;
    }
    calls.push({ method, params });
    const sendNotification = (notifMethod: string, notifParams: unknown): void => {
      send({ method: notifMethod, params: notifParams });
    };
    const reply = onCall ? onCall(method, params, id, sendNotification) : { result: {} };
    send({ id, ...reply });
  });
  return {
    url: peer.url,
    calls,
    close: () => peer.close(),
  };
}

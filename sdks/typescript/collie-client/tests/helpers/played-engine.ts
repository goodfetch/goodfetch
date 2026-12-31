// Test-only in-memory engine stand-in shared by `rpc.test.ts` and
// `file-saving.test.ts`: records each message the Client writes, signals
// readers through `next()` as each arrives, and lets the test drive replies,
// raw lines and stream end.
import { ClientConnection } from "../../src/client-connection.ts";
import { encodeMessage } from "../../src/framing.ts";
import { collieErrorClasses, collieOperationNames, type Page } from "../../src/generated/index.ts";
import type { Transport } from "../../src/rpc.ts";

/** The engine's side of an in-memory transport: what the Client wrote, and what it reads next. */
export interface PlayedEngine {
  readonly transport: Transport;
  /** Each message the Client wrote, parsed, as it arrives. */
  readonly written: Record<string, unknown>[];
  /** Sends the Client one message. */
  send(message: Readonly<Record<string, unknown>>): void;
  /** Sends the Client one line as it is, such as one that is no message. */
  sendLine(line: string): void;
  /** Ends the engine's side. */
  end(): void;
  /** The next message the Client writes, once it has. */
  next(): Promise<Record<string, unknown>>;
}

/** An in-memory engine stand-in with a FIFO `next()` signal over `written`. */
export function playedEngine(): PlayedEngine {
  const decoder = new TextDecoder();
  const encoder = new TextEncoder();
  const written: Record<string, unknown>[] = [];
  const waiting: ((message: Record<string, unknown>) => void)[] = [];
  let read = 0;
  let closed = false;
  let engine: ReadableStreamDefaultController<Uint8Array> | undefined;
  const readable = new ReadableStream<Uint8Array>({
    start(controller) {
      engine = controller;
    },
    cancel() {
      closed = true;
    },
  });
  const closeEngine = (): void => {
    if (!closed) {
      closed = true;
      engine?.close();
    }
  };
  const writable = new WritableStream<Uint8Array>({
    write(chunk) {
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- the Client writes one JSON-RPC object per write.
      written.push(JSON.parse(decoder.decode(chunk)) as Record<string, unknown>);
      while (read < written.length && waiting.length > 0) {
        const message = written[read];
        read += 1;
        if (message !== undefined) {
          waiting.shift()?.(message);
        }
      }
    },
    // The Client's close ends its input; the engine's output ends with it.
    close() {
      closeEngine();
    },
  });
  const controller = (): ReadableStreamDefaultController<Uint8Array> => {
    if (engine === undefined) {
      throw new TypeError("invariant: a ReadableStream starts at once");
    }
    return engine;
  };
  return {
    transport: { readable, writable },
    written,
    send: (message) => controller().enqueue(encodeMessage(message)),
    sendLine: (line) => controller().enqueue(encoder.encode(`${line}\n`)),
    end: closeEngine,
    next: () => {
      const message = written[read];
      if (message !== undefined) {
        read += 1;
        return Promise.resolve(message);
      }
      return new Promise((settle) => waiting.push(settle));
    },
  };
}

/** Answers Collie's `hello` handshake on `engine`. */
export async function answerCollieHello(engine: PlayedEngine): Promise<void> {
  const hello = await engine.next();
  engine.send({
    id: hello["id"],
    result: {
      protocol_version: "0.1",
      product: "collie",
      product_version: "0.0.0",
      engine_instance: "01J0000000000000000000000",
      resolved_settings: [],
    },
  });
}

/** Opens a Collie `ClientConnection`, Run, Session, and Page over a fresh `PlayedEngine`. */
export async function openPlayedPage(runId: string): Promise<{
  readonly engine: PlayedEngine;
  readonly connection: ClientConnection;
  readonly page: Page;
}> {
  const engine = playedEngine();
  const opening = ClientConnection.open({
    transport: engine.transport,
    needs: "collie",
    errorClasses: collieErrorClasses,
    operationNames: collieOperationNames,
  });
  await answerCollieHello(engine);
  const connection = await opening;

  const startRun = connection.start();
  const runReq = await engine.next();
  engine.send({
    id: runReq["id"],
    result: {
      run_id: runId,
      started_as: "new",
      lifecycle: "running",
      needs: "collie",
    },
  });
  const run = await startRun;

  const newSession = run.newSession();
  const sessReq = await engine.next();
  engine.send({ id: sessReq["id"], result: { session_id: "sess-1" } });
  const session = await newSession;

  const newPage = session.newPage();
  const pageReq = await engine.next();
  engine.send({ id: pageReq["id"], result: { page_id: "page-1" } });
  const page = await newPage;

  return { engine, connection, page };
}

/** Closes a `ClientConnection` opened by `openPlayedPage` by answering its `run.abort`. */
export async function closePlayedPage(
  engine: PlayedEngine,
  connection: ClientConnection,
  runId: string,
): Promise<void> {
  const closing = connection.close();
  const abortReq = await engine.next();
  engine.send({
    id: abortReq["id"],
    result: {
      run_id: runId,
      lifecycle: "stopped",
      verdict: "verified",
      completeness: "complete",
      started_at: "2026-01-01T00:00:00Z",
      ended_at: "2026-01-01T00:00:00Z",
      usage: {},
    },
  });
  await closing;
}

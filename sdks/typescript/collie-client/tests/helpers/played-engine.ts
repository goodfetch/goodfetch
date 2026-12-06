// Test-only in-memory engine stand-in shared by `rpc.test.ts` and
// `file-saving.test.ts`: records each message the Client writes, signals
// readers through `next()` as each arrives, and lets the test drive replies,
// raw lines and stream end.
import { encodeMessage } from "../../src/framing.ts";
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

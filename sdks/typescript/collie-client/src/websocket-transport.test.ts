// The WebSocket transport's framing and outbound backpressure: one
// newline-terminated chunk per incoming WebSocket message so LineDecoder
// decodes complete messages without partial-buffer copies, and buffered-byte
// reporting so Channel enforces maxQueuedWriteBytes against slow peers.
import { describe, expect, onTestFinished, test, vi } from "vitest";
import { LineDecoder, type Line } from "./framing.ts";
import { ClosedError, ConnectionOverloadedError } from "./generated/index.ts";
import { Channel, type ChannelOwner } from "./rpc.ts";
import { transportOfWebSocket } from "./websocket-transport.ts";

const LINE_FEED = 0x0a;
const encoder = new TextEncoder();

const owner: ChannelOwner = {
  operationNames: {},
  ended: () => Promise.resolve(new ClosedError("the transport ended")),
  failure: () => new ClosedError("the engine failed the call"),
};

/** Lets queued microtasks and I/O callbacks settle. */
async function settled(): Promise<void> {
  await new Promise((resolve) => setImmediate(resolve));
}

/** The error `promise` rejects with. */
async function failure(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  throw new Error("the call succeeded");
}

/**
 * In-memory WebSocket matching the DOM `WebSocket` contract so transport tests
 * drive message events, `bufferedAmount`, and close transitions directly.
 */
class FakeWebSocket extends EventTarget implements WebSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;

  readonly CONNECTING = 0;
  readonly OPEN = 1;
  readonly CLOSING = 2;
  readonly CLOSED = 3;

  binaryType: BinaryType = "arraybuffer";
  bufferedAmount = 0;
  readonly extensions = "";
  onclose: ((this: WebSocket, ev: CloseEvent) => unknown) | null = null;
  onerror: ((this: WebSocket, ev: Event) => unknown) | null = null;
  onmessage: ((this: WebSocket, ev: MessageEvent) => unknown) | null = null;
  onopen: ((this: WebSocket, ev: Event) => unknown) | null = null;
  readonly protocol = "";
  readyState: WebSocket["readyState"] = 1;
  readonly url = "ws://127.0.0.1:0/";
  readonly sent: string[] = [];
  readonly #holdBuffered: boolean;

  constructor(options: { readonly holdBuffered?: boolean } = {}) {
    super();
    this.#holdBuffered = options.holdBuffered ?? false;
  }

  send(data: string | ArrayBufferLike | Blob | ArrayBufferView): void {
    if (typeof data === "string") {
      this.sent.push(data);
      if (this.#holdBuffered) {
        this.bufferedAmount += encoder.encode(data).byteLength;
      }
    }
  }

  drain(bytes = this.bufferedAmount): void {
    this.bufferedAmount = Math.max(0, this.bufferedAmount - bytes);
  }

  close(): void {
    if (this.readyState === WebSocket.CLOSED) {
      return;
    }
    this.readyState = WebSocket.CLOSED;
    this.dispatchEvent(new Event("close"));
  }

  deliver(data: string | ArrayBuffer): void {
    this.dispatchEvent(new MessageEvent("message", { data }));
  }
}

async function readChunks(readable: ReadableStream<Uint8Array>): Promise<Uint8Array[]> {
  const chunks: Uint8Array[] = [];
  for await (const chunk of readable) {
    chunks.push(chunk);
  }
  return chunks;
}

describe("transportOfWebSocket framing", () => {
  test("emits one newline-terminated chunk per string message and decodes without LineDecoder copies", async () => {
    const socket = new FakeWebSocket();
    const transport = transportOfWebSocket(socket);
    const payload = '{"jsonrpc":"2.0","id":1,"result":{"text":"café"}}\n';
    const messageText = payload.slice(0, -1);

    socket.deliver(messageText);
    socket.close();

    const chunks = await readChunks(transport.readable);
    expect(chunks).toHaveLength(1);
    const [chunk] = chunks;
    expect(chunk).toBeDefined();
    expect(chunk?.at(-1)).toBe(LINE_FEED);
    expect(chunk).toEqual(encoder.encode(payload));

    const decoder = new LineDecoder();
    const lines: Line[] = [];
    // oxlint-disable-next-line vitest/no-restricted-vi-methods -- observes platform Uint8Array copies inside LineDecoder without replacing owned code.
    const setSpy = vi.spyOn(Uint8Array.prototype, "set");
    // oxlint-disable-next-line vitest/no-restricted-vi-methods -- as above.
    const sliceSpy = vi.spyOn(Uint8Array.prototype, "slice");
    try {
      for (const item of chunks) {
        decoder.push(item, (line) => {
          lines.push(line);
          return true;
        });
      }
      expect(setSpy).not.toHaveBeenCalled();
      expect(sliceSpy).not.toHaveBeenCalled();
    } finally {
      vi.restoreAllMocks();
    }

    expect(lines).toEqual([
      { kind: "message", message: { kind: "result", id: 1, result: { text: "café" } } },
    ]);
  });

  test("emits one newline-terminated chunk per ArrayBuffer message and preserves strict UTF-8 decoding", async () => {
    const socket = new FakeWebSocket();
    const transport = transportOfWebSocket(socket);

    const validBytes = encoder.encode('{"jsonrpc":"2.0","method":"é"}');
    const validBuf = validBytes.buffer.slice(
      validBytes.byteOffset,
      validBytes.byteOffset + validBytes.byteLength,
    );
    const invalidBytes = Uint8Array.of(0x7b, 0xff, 0x7d);
    const invalidBuf = invalidBytes.buffer.slice(0);

    socket.deliver(validBuf);
    socket.deliver(invalidBuf);
    socket.close();

    const chunks = await readChunks(transport.readable);
    expect(chunks).toHaveLength(2);
    expect(chunks[0]?.at(-1)).toBe(LINE_FEED);
    expect(chunks[1]?.at(-1)).toBe(LINE_FEED);

    const decoder = new LineDecoder();
    const lines: Line[] = [];
    for (const chunk of chunks) {
      decoder.push(chunk, (line) => {
        lines.push(line);
        return true;
      });
    }

    expect(lines).toEqual([
      { kind: "message", message: { kind: "notification", method: "é", params: undefined } },
      { kind: "invalid", line: "{\uFFFD}" },
    ]);
  });

  test("round-trips mixed string and ArrayBuffer messages including embedded line feeds", async () => {
    const socket = new FakeWebSocket();
    const transport = transportOfWebSocket(socket);

    const first = '{"jsonrpc":"2.0","id":1,"result":{"ok":true}}';
    const secondBytes = encoder.encode(
      '{"jsonrpc":"2.0","method":"a"}\n{"jsonrpc":"2.0","method":"b"}',
    );
    const secondBuf = secondBytes.buffer.slice(
      secondBytes.byteOffset,
      secondBytes.byteOffset + secondBytes.byteLength,
    );

    socket.deliver(first);
    socket.deliver(secondBuf);
    socket.close();

    const chunks = await readChunks(transport.readable);
    expect(chunks).toHaveLength(2);

    const decoder = new LineDecoder();
    const lines: Line[] = [];
    for (const chunk of chunks) {
      decoder.push(chunk, (line) => {
        lines.push(line);
        return true;
      });
    }

    expect(lines).toEqual([
      { kind: "message", message: { kind: "result", id: 1, result: { ok: true } } },
      { kind: "message", message: { kind: "notification", method: "a", params: undefined } },
      { kind: "message", message: { kind: "notification", method: "b", params: undefined } },
    ]);
  });
});

describe("transportOfWebSocket bufferedAmount backpressure", () => {
  test(
    "refuses subsequent calls with connection_overloaded while socket.bufferedAmount remains past maxQueuedWriteBytes",
    { tags: ["error:connection_overloaded"] },
    async () => {
      const socket = new FakeWebSocket({ holdBuffered: true });
      const transport = transportOfWebSocket(socket);
      const channel = new Channel(transport, owner, { maxQueuedWriteBytes: 100 });
      const pending: Promise<unknown>[] = [];
      onTestFinished(async () => {
        socket.close();
        await channel.ended;
        await Promise.all(pending);
      });
      await settled();

      pending.push(channel.call("sample.echo", { text: "x".repeat(60) }).catch(() => undefined));
      // Even after the writable sink microtask settles, bufferedAmount still holds the unsent frame.
      await settled();
      expect(socket.bufferedAmount).toBeGreaterThan(60);

      const overloaded = await failure(channel.call("sample.echo", { text: "y".repeat(40) }));
      expect(overloaded).toBeInstanceOf(ConnectionOverloadedError);
      expect(overloaded).toMatchObject({
        code: "connection_overloaded",
        details: { bound: "queued_write_bytes", value: 100 },
      });
      expect(socket.sent).toHaveLength(1);

      socket.drain();
      const accepted = channel.call("sample.echo", { text: "ok" });
      await settled();
      expect(socket.sent).toHaveLength(2);
      socket.deliver('{"jsonrpc":"2.0","id":2,"result":"drained"}');
      await expect(accepted).resolves.toBe("drained");
    },
  );

  test(
    "does not double-count synchronous socket.bufferedAmount updates across back-to-back calls",
    { tags: ["error:connection_overloaded"] },
    async () => {
      const socket = new FakeWebSocket({ holdBuffered: true });
      const transport = transportOfWebSocket(socket);
      const channel = new Channel(transport, owner, { maxQueuedWriteBytes: 150 });
      const pending: Promise<unknown>[] = [];
      onTestFinished(async () => {
        socket.close();
        await channel.ended;
        await Promise.all(pending);
      });
      await settled();

      // Each encoded message is ~57 bytes: two fit under 150 bytes without false overload, third exceeds 150.
      pending.push(channel.call("sample.echo", { n: 1 }).catch(() => undefined));
      pending.push(channel.call("sample.echo", { n: 2 }).catch(() => undefined));
      const third = await failure(channel.call("sample.echo", { n: 3 }));
      await settled();

      expect(socket.sent).toHaveLength(2);
      expect(third).toMatchObject({
        code: "connection_overloaded",
        details: { bound: "queued_write_bytes", value: 150 },
      });
    },
  );

  test(
    "accepts one message larger than maxQueuedWriteBytes when the WebSocket queue is empty, then refuses another until drained",
    { tags: ["error:connection_overloaded"] },
    async () => {
      const socket = new FakeWebSocket({ holdBuffered: true });
      const transport = transportOfWebSocket(socket);
      const channel = new Channel(transport, owner, { maxQueuedWriteBytes: 20 });
      const pending: Promise<unknown>[] = [];
      onTestFinished(async () => {
        socket.close();
        await channel.ended;
        await Promise.all(pending);
      });
      await settled();

      pending.push(channel.call("sample.echo", { text: "x".repeat(80) }).catch(() => undefined));
      await settled();
      expect(socket.sent).toHaveLength(1);

      const second = await failure(channel.call("sample.echo", {}));
      expect(second).toMatchObject({
        code: "connection_overloaded",
        details: { bound: "queued_write_bytes", value: 20 },
      });
      expect(socket.sent).toHaveLength(1);

      socket.drain();
      const afterDrain = channel.call("sample.echo", { text: "z".repeat(80) });
      await settled();
      expect(socket.sent).toHaveLength(2);
      socket.deliver('{"jsonrpc":"2.0","id":2,"result":"sent"}');
      await expect(afterDrain).resolves.toBe("sent");
    },
  );
});

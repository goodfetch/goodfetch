// The WebSocket transport's framing: one newline-terminated chunk per incoming
// WebSocket message so LineDecoder decodes complete messages without buffering
// into partial storage or allocating a joined copy.
import { describe, expect, test, vi } from "vitest";
import { LineDecoder, type Line } from "./framing.ts";
import { transportOfWebSocket } from "./websocket-transport.ts";

const LINE_FEED = 0x0a;
const encoder = new TextEncoder();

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

  send(data: string | ArrayBufferLike | Blob | ArrayBufferView): void {
    if (typeof data === "string") {
      this.sent.push(data);
    }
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

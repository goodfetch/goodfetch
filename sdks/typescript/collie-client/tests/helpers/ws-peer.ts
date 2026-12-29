// Minimal loopback RFC 6455 JSON-RPC WebSocket peer for testing real redirect
// handshakes and streamed operations over WebSocket in unit tests.
import { createHash } from "node:crypto";
import { createServer, type Server } from "node:http";
import type { Duplex } from "node:stream";
import { isRecord } from "../../src/framing.ts";

/** A loopback JSON-RPC WebSocket peer started by `startWsPeer`. */
export interface WsPeer {
  readonly url: string;
  readonly received: Record<string, unknown>[];
  readonly closedCount: () => number;
  closeAllSockets(): void;
  close(): Promise<void>;
}

function encodeWsTextFrame(text: string): Buffer {
  const payload = Buffer.from(text, "utf8");
  if (payload.length < 126) {
    return Buffer.concat([Buffer.from([0x81, payload.length]), payload]);
  }
  const header = Buffer.alloc(4);
  header[0] = 0x81;
  header[1] = 126;
  header.writeUInt16BE(payload.length, 2);
  return Buffer.concat([header, payload]);
}

function decodeWsFrames(
  buffer: Buffer,
  onText: (text: string) => void,
  onClose: () => void,
): Buffer {
  let offset = 0;
  while (offset + 2 <= buffer.length) {
    const opcode = (buffer[offset] ?? 0) & 0x0f;
    const second = buffer[offset + 1] ?? 0;
    const masked = (second & 0x80) !== 0;
    let len = second & 0x7f;
    let pos = offset + 2;
    if (len === 126) {
      if (pos + 2 > buffer.length) break;
      len = buffer.readUInt16BE(pos);
      pos += 2;
    } else if (len === 127) {
      if (pos + 8 > buffer.length) break;
      len = Number(buffer.readBigUInt64BE(pos));
      pos += 8;
    }
    const maskLen = masked ? 4 : 0;
    if (pos + maskLen + len > buffer.length) break;
    const payload = Buffer.alloc(len);
    if (masked) {
      const mask = buffer.subarray(pos, pos + 4);
      pos += 4;
      for (let i = 0; i < len; i += 1) {
        payload[i] = (buffer[pos + i] ?? 0) ^ (mask[i % 4] ?? 0);
      }
    } else {
      buffer.copy(payload, 0, pos, pos + len);
    }
    offset = pos + len;
    if (opcode === 0x8) {
      onClose();
    } else if (opcode === 0x1) {
      onText(payload.toString("utf8"));
    }
  }
  return Buffer.from(buffer.subarray(offset));
}

/** Starts a loopback RFC 6455 JSON-RPC WebSocket peer on an ephemeral port. */
export async function startWsPeer(
  onMessage: (
    message: Record<string, unknown>,
    send: (reply: Record<string, unknown>) => void,
    socket: Duplex,
  ) => void | Promise<void>,
): Promise<WsPeer> {
  const received: Record<string, unknown>[] = [];
  const sockets = new Set<Duplex>();
  let closed = 0;
  const server: Server = createServer();
  server.on("upgrade", (req, socket) => {
    const key = req.headers["sec-websocket-key"];
    if (typeof key !== "string") {
      socket.destroy();
      return;
    }
    const accept = createHash("sha1")
      .update(`${key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`)
      .digest("base64");
    const proto = req.headers["sec-websocket-protocol"]?.split(",")[0]?.trim() ?? "goodfetch.v0";
    socket.write(
      [
        "HTTP/1.1 101 Switching Protocols",
        "Upgrade: websocket",
        "Connection: Upgrade",
        `Sec-WebSocket-Accept: ${accept}`,
        `Sec-WebSocket-Protocol: ${proto}`,
        "",
        "",
      ].join("\r\n"),
    );
    sockets.add(socket);
    const send = (reply: Record<string, unknown>): void => {
      if (!socket.destroyed) {
        socket.write(encodeWsTextFrame(JSON.stringify({ jsonrpc: "2.0", ...reply })));
      }
    };
    let pending: Buffer = Buffer.alloc(0);
    socket.on("data", (chunk: Buffer) => {
      pending = decodeWsFrames(
        Buffer.concat([pending, chunk]),
        (text) => {
          const parsed: unknown = JSON.parse(text);
          if (isRecord(parsed)) {
            received.push(parsed);
            void onMessage(parsed, send, socket);
          }
        },
        () => {
          socket.end();
        },
      );
    });
    socket.on("close", () => {
      sockets.delete(socket);
      closed += 1;
    });
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  if (address === null || typeof address === "string") {
    throw new Error("expected TCP server address");
  }
  return {
    url: `ws://127.0.0.1:${address.port}`,
    received,
    closedCount: () => closed,
    closeAllSockets: () => {
      for (const s of sockets) {
        s.destroy();
      }
    },
    close: () =>
      new Promise<void>((resolve) => {
        for (const s of sockets) {
          s.destroy();
        }
        server.close(() => resolve());
      }),
  };
}

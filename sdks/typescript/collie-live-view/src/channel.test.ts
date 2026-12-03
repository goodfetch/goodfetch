// Covers: story:12-60 (ADRs 0031, 0149).
import { afterEach, describe, expect, test, vi } from "vitest";
import { WebSocketServer, type WebSocket as WsSocket } from "ws";
import {
  LiveViewChannel,
  type LiveViewConnectionEventDetail,
  type LiveViewControlEventDetail,
  type LiveViewSessionEventDetail,
} from "./channel.ts";

interface ServerHandle {
  readonly url: string;
  readonly received: unknown[];
  readonly sockets: WsSocket[];
  send(message: unknown): void;
  waitForReceived(count: number): Promise<void>;
  close(): Promise<void>;
}

const servers: ServerHandle[] = [];

async function startWsServer(): Promise<ServerHandle> {
  const wss = new WebSocketServer({ host: "127.0.0.1", port: 0 });
  await new Promise<void>((resolve) => wss.once("listening", resolve));
  const address = wss.address();
  if (address === null || typeof address === "string") {
    throw new Error("Expected TCP address for WebSocketServer");
  }
  const received: unknown[] = [];
  const sockets: WsSocket[] = [];
  const waiters: Array<() => void> = [];

  wss.on("connection", (socket) => {
    sockets.push(socket);
    socket.on("message", (data) => {
      const text = Buffer.isBuffer(data)
        ? data.toString("utf8")
        : Array.isArray(data)
          ? Buffer.concat(data).toString("utf8")
          : Buffer.from(data).toString("utf8");
      received.push(JSON.parse(text));
      for (const wake of waiters.splice(0)) {
        wake();
      }
    });
  });

  const handle: ServerHandle = {
    url: `ws://127.0.0.1:${address.port}/live-view`,
    received,
    sockets,
    send(message: unknown) {
      const text = JSON.stringify(message);
      for (const socket of sockets) {
        if (socket.readyState === socket.OPEN) {
          socket.send(text);
        }
      }
    },
    async waitForReceived(count: number) {
      while (received.length < count) {
        await new Promise<void>((resolve) => waiters.push(resolve));
      }
    },
    async close() {
      for (const socket of sockets) {
        socket.close();
      }
      await new Promise<void>((resolve) => wss.close(() => resolve()));
    },
  };
  servers.push(handle);
  return handle;
}

afterEach(async () => {
  while (servers.length > 0) {
    const server = servers.pop();
    if (server !== undefined) {
      await server.close();
    }
  }
});

describe("LiveViewChannel", () => {
  test(
    "opens with grant, emits connection/control/session events, and sends control & ack messages",
    { tags: ["story:12-60"] },
    async () => {
      const server = await startWsServer();
      const connections: LiveViewConnectionEventDetail[] = [];
      const controls: LiveViewControlEventDetail[] = [];
      const sessions: LiveViewSessionEventDetail[] = [];

      const channel = new LiveViewChannel({
        url: server.url,
        session: "ses-42",
        token: "grant-tok-1",
        screen: { width: 1024, height: 768, devicePixelRatio: 1 },
        onConnection: (detail) => connections.push(detail),
        onControl: (detail) => controls.push(detail),
        onSession: (detail) => sessions.push(detail),
      });

      channel.open();
      await server.waitForReceived(1);
      expect(server.received[0]).toEqual({
        kind: "open",
        token: "grant-tok-1",
        session: "ses-42",
        screen: { width: 1024, height: 768, device_pixel_ratio: 1 },
      });

      server.send({ kind: "opened", session: "ses-42", tier: "screencast" });
      server.send({ kind: "tabs", tabs: [{ page: "page-1", paused: false }], shown: "page-1" });
      server.send({ kind: "control", holder: "waiting" });
      server.send({
        kind: "frame",
        frame: 1,
        page: "page-1",
        width: 1024,
        height: 768,
        data: "ZmFrZQ==",
      });

      await vi.waitFor(() => {
        expect(connections.some((c) => c.status === "connected")).toBe(true);
        expect(controls.some((c) => c.holder === "waiting")).toBe(true);
        expect(sessions.some((s) => s.kind === "frame" && s.frame === 1)).toBe(true);
      });

      channel.acknowledge(1);
      channel.takeControl();
      channel.handBack();
      await server.waitForReceived(4);
      expect(server.received.slice(1, 4)).toEqual([
        { kind: "acknowledge", frame: 1 },
        { kind: "control", act: "take" },
        { kind: "control", act: "hand_back" },
      ]);

      server.send({ kind: "ended", reason: "grant_revoked" });
      await vi.waitFor(() => {
        expect(
          connections.some((c) => c.status === "disconnected" && c.reason === "grant_revoked"),
        ).toBe(true);
        expect(sessions.some((s) => s.kind === "ended" && s.reason === "grant_revoked")).toBe(true);
      });

      channel.disconnect();
    },
  );

  test(
    "follows redirect to owning daemon with new single-use token",
    { tags: ["story:12-60"] },
    async () => {
      const first = await startWsServer();
      const second = await startWsServer();
      const connections: LiveViewConnectionEventDetail[] = [];

      const channel = new LiveViewChannel({
        url: first.url,
        session: "ses-99",
        token: "tok-initial",
        screen: { width: 800, height: 600, devicePixelRatio: 1 },
        onConnection: (detail) => connections.push(detail),
      });

      channel.open();
      await first.waitForReceived(1);
      first.send({
        kind: "redirect",
        url: second.url,
        token: "tok-redirected",
        owner: "daemon-2",
      });

      await second.waitForReceived(1);
      expect(second.received[0]).toEqual({
        kind: "open",
        token: "tok-redirected",
        session: "ses-99",
        screen: { width: 800, height: 600, device_pixel_ratio: 1 },
      });

      second.send({ kind: "opened", session: "ses-99", tier: "screencast" });
      await vi.waitFor(() => {
        expect(connections.some((c) => c.status === "connected" && c.session === "ses-99")).toBe(
          true,
        );
      });

      channel.disconnect();
    },
  );
});

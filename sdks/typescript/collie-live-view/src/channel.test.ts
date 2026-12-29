// Covers: story:12-60 (ADRs 0031, 0149).
import { afterEach, describe, expect, test } from "vitest";
import { WebSocketServer, type WebSocket as WsSocket } from "ws";
import {
  LiveViewChannel,
  normalizeLiveViewUrl,
  type LiveViewConnectionEventDetail,
  type LiveViewControlEventDetail,
  type LiveViewSessionEventDetail,
} from "./channel.ts";

interface ServerHandle {
  readonly url: string;
  readonly httpBaseUrl: string;
  readonly requestPaths: string[];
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
  const requestPaths: string[] = [];
  const received: unknown[] = [];
  const sockets: WsSocket[] = [];
  const waiters: Array<() => void> = [];

  wss.on("connection", (socket, request) => {
    requestPaths.push(request.url ?? "");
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
    httpBaseUrl: `http://127.0.0.1:${address.port}`,
    requestPaths,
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

function createSignal<T>() {
  const items: T[] = [];
  const waiters: Array<() => void> = [];
  return {
    items,
    push(item: T) {
      items.push(item);
      for (const wake of waiters.splice(0)) {
        wake();
      }
    },
    async waitUntil(predicate: (current: readonly T[]) => boolean): Promise<void> {
      while (!predicate(items)) {
        await new Promise<void>((resolve) => waiters.push(resolve));
      }
    },
  };
}

describe("LiveViewChannel", () => {
  test(
    "opens with grant, emits connection/control/session events, and sends control & ack messages",
    { tags: ["story:12-60"] },
    async () => {
      const server = await startWsServer();
      const connections = createSignal<LiveViewConnectionEventDetail>();
      const controls = createSignal<LiveViewControlEventDetail>();
      const sessions = createSignal<LiveViewSessionEventDetail>();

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

      await Promise.all([
        connections.waitUntil((list) => list.some((c) => c.status === "connected")),
        controls.waitUntil((list) => list.some((c) => c.holder === "waiting")),
        sessions.waitUntil((list) => list.some((s) => s.kind === "frame" && s.frame === 1)),
      ]);

      channel.acknowledge(1);
      channel.takeControl();
      channel.sendInput({
        device: "key",
        press: "down",
        code: "KeyQ",
        key: "a",
      });
      channel.handBack();
      await server.waitForReceived(5);
      expect(server.received.slice(1, 5)).toEqual([
        { kind: "acknowledge", frame: 1 },
        { kind: "control", act: "take" },
        {
          kind: "input",
          input: { device: "key", press: "down", code: "KeyQ", key: "a" },
        },
        { kind: "control", act: "hand_back" },
      ]);

      server.send({ kind: "ended", reason: "grant_revoked" });
      await Promise.all([
        connections.waitUntil((list) =>
          list.some((c) => c.status === "disconnected" && c.reason === "grant_revoked"),
        ),
        sessions.waitUntil((list) =>
          list.some((s) => s.kind === "ended" && s.reason === "grant_revoked"),
        ),
      ]);

      channel.disconnect();
    },
  );

  test(
    "follows redirect to owning daemon with new single-use token",
    { tags: ["story:12-60"] },
    async () => {
      const first = await startWsServer();
      const second = await startWsServer();
      const connections = createSignal<LiveViewConnectionEventDetail>();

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
      await connections.waitUntil((list) =>
        list.some((c) => c.status === "connected" && c.session === "ses-99"),
      );

      channel.disconnect();
    },
  );

  test(
    "accepts explicit undefined for optional properties under exactOptionalPropertyTypes",
    { tags: ["story:12-60"] },
    () => {
      const channel = new LiveViewChannel({
        url: "ws://127.0.0.1:1/live-view",
        session: "ses-undef",
        token: "tok-undef",
        screen: { width: 800, height: 600, devicePixelRatio: 1 },
        onConnection: undefined,
        onControl: undefined,
        onSession: undefined,
      });
      const connectionDetail: LiveViewConnectionEventDetail = {
        status: "disconnected",
        session: undefined,
        tier: undefined,
        reason: undefined,
        error: undefined,
      };
      const controlDetail: LiveViewControlEventDetail = {
        holder: "automation",
        holderName: undefined,
        outcome: undefined,
        requester: undefined,
        requestEnded: undefined,
        idleWarning: undefined,
        releasedReason: undefined,
      };
      expect(channel.status).toBe("disconnected");
      expect(connectionDetail.status).toBe("disconnected");
      expect(controlDetail.holder).toBe("automation");
    },
  );

  test(
    "resets redirect budget on opened and across disconnect/reconnect",
    { tags: ["story:12-60"] },
    async () => {
      const s1 = await startWsServer();
      const s2 = await startWsServer();
      const s3 = await startWsServer();
      const connections = createSignal<LiveViewConnectionEventDetail>();

      const channel = new LiveViewChannel({
        url: s1.url,
        session: "ses-redir",
        token: "tok-0",
        screen: { width: 800, height: 600, devicePixelRatio: 1 },
        onConnection: (detail) => connections.push(detail),
      });

      // Cycle 1: two redirects -> opened resets redirect counter.
      channel.open();
      await s1.waitForReceived(1);
      s1.send({ kind: "redirect", url: s2.url, token: "tok-1", owner: "n2" });
      await s2.waitForReceived(1);
      s2.send({ kind: "redirect", url: s3.url, token: "tok-2", owner: "n3" });
      await s3.waitForReceived(1);
      s3.send({ kind: "opened", session: "ses-redir", tier: "screencast" });
      await connections.waitUntil(
        (list) => list.filter((c) => c.status === "connected").length === 1,
      );

      // Cycle 2: disconnect & reopen, then perform two more redirects (4 total > MAX_REDIRECTS=3).
      channel.disconnect();
      channel.open();
      await s3.waitForReceived(2);
      s3.send({ kind: "redirect", url: s2.url, token: "tok-3", owner: "n2" });
      await s2.waitForReceived(2);
      s2.send({ kind: "redirect", url: s1.url, token: "tok-4", owner: "n1" });
      await s1.waitForReceived(2);
      s1.send({ kind: "opened", session: "ses-redir", tier: "screencast" });

      await connections.waitUntil(
        (list) => list.filter((c) => c.status === "connected").length === 2,
      );
      expect(connections.items.some((c) => c.error?.code === "redirect_limit")).toBe(false);
      channel.disconnect();
    },
  );

  test(
    "normalizes daemon.advertise_url redirect targets to ws(s)://.../live-view",
    { tags: ["story:12-60"] },
    async () => {
      expect(normalizeLiveViewUrl("http://127.0.0.1:7878")).toBe("ws://127.0.0.1:7878/live-view");
      expect(normalizeLiveViewUrl("http://127.0.0.1:7878/")).toBe("ws://127.0.0.1:7878/live-view");
      expect(normalizeLiveViewUrl("https://daemon-2.example.test")).toBe(
        "wss://daemon-2.example.test/live-view",
      );
      expect(normalizeLiveViewUrl("https://daemon-2.example.test:8443/")).toBe(
        "wss://daemon-2.example.test:8443/live-view",
      );
      expect(normalizeLiveViewUrl("ws://127.0.0.1:7878")).toBe("ws://127.0.0.1:7878/live-view");
      expect(normalizeLiveViewUrl("wss://daemon-2.example.test/live-view")).toBe(
        "wss://daemon-2.example.test/live-view",
      );

      const first = await startWsServer();
      const second = await startWsServer();
      const connections = createSignal<LiveViewConnectionEventDetail>();

      const channel = new LiveViewChannel({
        url: first.url,
        session: "ses-adv",
        token: "tok-initial",
        screen: { width: 800, height: 600, devicePixelRatio: 1 },
        onConnection: (detail) => connections.push(detail),
      });

      channel.open();
      await first.waitForReceived(1);
      // Real Group redirect carries `daemon.advertise_url` (http://host:port, no path).
      first.send({
        kind: "redirect",
        url: second.httpBaseUrl,
        token: "tok-from-advertise-url",
        owner: "worker-adv",
      });

      await second.waitForReceived(1);
      expect(second.requestPaths).toEqual(["/live-view"]);
      expect(second.received[0]).toEqual({
        kind: "open",
        token: "tok-from-advertise-url",
        session: "ses-adv",
        screen: { width: 800, height: 600, device_pixel_ratio: 1 },
      });

      second.send({ kind: "opened", session: "ses-adv", tier: "screencast" });
      await connections.waitUntil((list) =>
        list.some((c) => c.status === "connected" && c.session === "ses-adv"),
      );

      channel.disconnect();
    },
  );

  test(
    "carries WebRTC offer/answer/candidate signals over the channel",
    { tags: ["story:12-39"] },
    async () => {
      const server = await startWsServer();
      const signals = createSignal<{
        readonly step: string;
        readonly sdp?: string;
        readonly candidate?: string;
      }>();

      const channel = new LiveViewChannel({
        url: server.url,
        session: "ses-rtc",
        token: "tok-rtc",
        screen: { width: 1280, height: 720, devicePixelRatio: 1 },
        onSignal: (signal) => signals.push(signal),
      });

      channel.open();
      await server.waitForReceived(1);
      server.send({ kind: "opened", session: "ses-rtc", tier: "screencast" });

      channel.sendSignal({ step: "offer", sdp: "v=0\r\noffer-sdp" });
      channel.sendSignal({
        step: "candidate",
        candidate: "candidate:1 1 UDP 2130706431 127.0.0.1 5000 typ host",
      });
      await server.waitForReceived(3);

      expect(server.received[1]).toEqual({
        kind: "signal",
        signal: { step: "offer", sdp: "v=0\r\noffer-sdp" },
      });
      expect(server.received[2]).toEqual({
        kind: "signal",
        signal: {
          step: "candidate",
          candidate: "candidate:1 1 UDP 2130706431 127.0.0.1 5000 typ host",
        },
      });

      server.send({ kind: "signal", signal: { step: "answer", sdp: "v=0\r\nanswer-sdp" } });
      await signals.waitUntil((list) => list.length === 1);
      expect(signals.items[0]).toEqual({ step: "answer", sdp: "v=0\r\nanswer-sdp" });

      channel.disconnect();
    },
  );
});

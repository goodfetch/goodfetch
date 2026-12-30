// Covers: story:12-39 (ADRs 0031, 0130).
import { afterEach, describe, expect, test } from "vitest";
import { WebSocketServer, type WebSocket as WsSocket } from "ws";
import { LiveViewChannel } from "./channel.ts";
import { mapClientPoint } from "./input.ts";
import {
  LiveViewWebRtcSession,
  type LiveViewCanvasSurface,
  type LiveViewRtcPeer,
  type LiveViewVideoSurface,
} from "./webrtc.ts";

interface Deferred<T = void> {
  readonly promise: Promise<T>;
  resolve(value: T): void;
  reject(error: unknown): void;
}

function createDeferred<T = void>(): Deferred<T> {
  let resolveFn: ((value: T) => void) | undefined;
  let rejectFn: ((error: unknown) => void) | undefined;
  const promise = new Promise<T>((resolve, reject) => {
    resolveFn = resolve;
    rejectFn = reject;
  });
  return {
    promise,
    resolve(value: T) {
      resolveFn?.(value);
    },
    reject(error: unknown) {
      rejectFn?.(error);
    },
  };
}

class FakeVideoSurface implements LiveViewVideoSurface {
  srcObject: MediaProvider | null = null;
  hidden: boolean | string = true;
  paused = true;
  videoWidth = 0;
  videoHeight = 0;
  playCalls = 0;
  failNextPlay = false;

  readonly #listeners = new Map<string, Set<() => void>>();

  async play(): Promise<void> {
    this.playCalls += 1;
    if (this.failNextPlay) {
      throw new Error("autoplay rejected");
    }
    this.paused = false;
  }

  addEventListener(type: "loadedmetadata" | "resize" | "playing", listener: () => void): void {
    let set = this.#listeners.get(type);
    if (set === undefined) {
      set = new Set();
      this.#listeners.set(type, set);
    }
    set.add(listener);
  }

  removeEventListener(type: "loadedmetadata" | "resize" | "playing", listener: () => void): void {
    this.#listeners.get(type)?.delete(listener);
  }

  dispatch(type: "loadedmetadata" | "resize" | "playing"): void {
    for (const listener of this.#listeners.get(type) ?? []) {
      listener();
    }
  }
}

class FakeRtcPeer implements LiveViewRtcPeer {
  iceConnectionState: RTCIceConnectionState = "new";
  localDescription: { readonly sdp?: string | undefined } | null = null;
  closed = false;
  remoteDescriptionSet = false;
  readonly addedCandidates: RTCIceCandidateInit[] = [];
  readonly transceivers: Array<{ readonly mid: string | null }> = [];
  readonly setLocalGate = createDeferred();
  readonly setRemoteGate = createDeferred();
  autoResolveLocal = true;
  autoResolveRemote = true;
  emitCandidateDuringSetLocal: string | null = null;

  readonly #iceCandidateListeners: Array<
    (event: { readonly candidate: { readonly candidate: string } | null }) => void
  > = [];
  readonly #trackListeners: Array<
    (event: { readonly track: MediaStreamTrack; readonly streams: readonly MediaStream[] }) => void
  > = [];
  readonly #iceStateListeners: Array<() => void> = [];

  addTransceiver(_trackOrKind: "video", _init: RTCRtpTransceiverInit): unknown {
    this.transceivers.push({ mid: "0" });
    return {};
  }

  getTransceivers(): readonly { readonly mid: string | null }[] {
    return this.transceivers;
  }

  async createOffer(): Promise<RTCSessionDescriptionInit> {
    return {
      type: "offer",
      sdp: "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=rtpmap:96 VP8/90000\r\n",
    };
  }

  async setLocalDescription(description: RTCSessionDescriptionInit): Promise<void> {
    this.localDescription = { sdp: description.sdp };
    if (this.emitCandidateDuringSetLocal !== null) {
      this.emitIceCandidate(this.emitCandidateDuringSetLocal);
    }
    if (!this.autoResolveLocal) {
      await this.setLocalGate.promise;
    }
  }

  async setRemoteDescription(_description: RTCSessionDescriptionInit): Promise<void> {
    if (!this.autoResolveRemote) {
      await this.setRemoteGate.promise;
    }
    this.remoteDescriptionSet = true;
  }

  async addIceCandidate(candidate: RTCIceCandidateInit): Promise<void> {
    if (!this.remoteDescriptionSet) {
      throw new Error("InvalidStateError: remote description was null");
    }
    this.addedCandidates.push(candidate);
  }

  addEventListener(
    type: "icecandidate",
    listener: (event: { readonly candidate: { readonly candidate: string } | null }) => void,
  ): void;
  addEventListener(
    type: "track",
    listener: (event: {
      readonly track: MediaStreamTrack;
      readonly streams: readonly MediaStream[];
    }) => void,
  ): void;
  addEventListener(type: "iceconnectionstatechange", listener: () => void): void;
  addEventListener(
    type: "icecandidate" | "track" | "iceconnectionstatechange",
    listener: unknown,
  ): void {
    if (type === "icecandidate") {
      this.#iceCandidateListeners.push(
        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- narrowed by overload discriminant.
        listener as (event: { readonly candidate: { readonly candidate: string } | null }) => void,
      );
    } else if (type === "track") {
      this.#trackListeners.push(
        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- narrowed by overload discriminant.
        listener as (event: {
          readonly track: MediaStreamTrack;
          readonly streams: readonly MediaStream[];
        }) => void,
      );
    } else {
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- narrowed by overload discriminant.
      this.#iceStateListeners.push(listener as () => void);
    }
  }

  close(): void {
    this.closed = true;
    this.iceConnectionState = "closed";
    this.setLocalGate.resolve();
    this.setRemoteGate.resolve();
  }

  emitIceCandidate(candidate: string): void {
    for (const listener of this.#iceCandidateListeners) {
      listener({ candidate: { candidate } });
    }
  }

  emitTrack(): void {
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- minimal fake MediaStream/MediaStreamTrack for Node unit test.
    const fakeStream = {} as MediaStream;
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- minimal fake MediaStream/MediaStreamTrack for Node unit test.
    const fakeTrack = {} as MediaStreamTrack;
    for (const listener of this.#trackListeners) {
      listener({ track: fakeTrack, streams: [fakeStream] });
    }
  }

  setIceConnectionState(state: RTCIceConnectionState): void {
    this.iceConnectionState = state;
    for (const listener of this.#iceStateListeners) {
      listener();
    }
  }
}

interface WsHarness {
  readonly url: string;
  readonly received: unknown[];
  send(message: unknown): void;
  waitForReceived(count: number): Promise<void>;
  close(): Promise<void>;
}

const harnesses: WsHarness[] = [];

async function startWsHarness(): Promise<WsHarness> {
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

  const handle: WsHarness = {
    url: `ws://127.0.0.1:${address.port}/live-view`,
    received,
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
  harnesses.push(handle);
  return handle;
}

afterEach(async () => {
  while (harnesses.length > 0) {
    const h = harnesses.pop();
    if (h !== undefined) {
      await h.close();
    }
  }
});

describe("LiveViewWebRtcSession", () => {
  test(
    "keeps negotiating peer open across pre-offer JPEG frames and swaps canvas to video only once ICE connects or video plays",
    { tags: ["story:12-39"] },
    async () => {
      const ws = await startWsHarness();
      const video = new FakeVideoSurface();
      const canvas: LiveViewCanvasSurface = { hidden: false };
      const peer = new FakeRtcPeer();
      peer.autoResolveLocal = false;

      let session: LiveViewWebRtcSession | null = null;
      const getSession = (): LiveViewWebRtcSession | null => session;
      const framesSeen: number[] = [];

      const channel = new LiveViewChannel({
        url: ws.url,
        session: "ses-pre-offer",
        token: "tok-1",
        screen: { width: 1280, height: 720, devicePixelRatio: 1 },
        onConnection: (detail) => {
          if (detail.status === "connected") {
            session = new LiveViewWebRtcSession({
              video,
              canvas,
              sendSignal: (signal) => channel.sendSignal(signal),
              createPeer: () => peer,
            });
            session.start();
          }
        },
        onSignal: (signal) => getSession()?.handleSignal(signal),
        onSession: (detail) => {
          if (detail.kind === "frame") {
            getSession()?.handleJpegFrame();
            framesSeen.push(detail.frame);
            channel.acknowledge(detail.frame);
          }
        },
      });

      channel.open();
      await ws.waitForReceived(1);
      ws.send({ kind: "opened", session: "ses-pre-offer", tier: "screencast" });

      // Pre-offer JPEG frame arrives while setLocalDescription is still pending.
      ws.send({
        kind: "frame",
        frame: 1,
        page: "p1",
        width: 800,
        height: 600,
        data: "ZmFrZQ==",
      });
      await ws.waitForReceived(2);

      expect(framesSeen).toEqual([1]);
      expect(peer.closed).toBe(false);
      expect(canvas.hidden).toBe(false);
      expect(video.hidden).toBe(true);

      // Finish offer generation -> offer sent on wire.
      peer.setLocalGate.resolve();
      await ws.waitForReceived(3);
      expect(ws.received[2]).toEqual({
        kind: "signal",
        signal: {
          step: "offer",
          sdp: "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=rtpmap:96 VP8/90000\r\n",
        },
      });

      // Another pre-answer JPEG frame still leaves negotiating peer open on <canvas>.
      ws.send({
        kind: "frame",
        frame: 2,
        page: "p1",
        width: 800,
        height: 600,
        data: "ZmFrZQ==",
      });
      await ws.waitForReceived(4);
      expect(peer.closed).toBe(false);
      expect(canvas.hidden).toBe(false);
      expect(video.hidden).toBe(true);

      // Answer + track arrive while ICE is still checking -> still on <canvas>.
      ws.send({ kind: "signal", signal: { step: "answer", sdp: "v=0\r\nanswer" } });
      await new Promise<void>((resolve) => setTimeout(resolve, 10));
      peer.emitTrack();
      expect(video.srcObject).not.toBeNull();
      expect(canvas.hidden).toBe(false);
      expect(video.hidden).toBe(true);

      // ICE reaches connected -> switches to <video> and hides <canvas>.
      peer.setIceConnectionState("connected");
      expect(canvas.hidden).toBe(true);
      expect(video.hidden).toBe(false);

      channel.disconnect();
      getSession()?.close();
    },
  );

  test(
    "queues local icecandidates until after offer is sent and remote candidates until after setRemoteDescription(answer)",
    { tags: ["story:12-39"] },
    async () => {
      const ws = await startWsHarness();
      const video = new FakeVideoSurface();
      const canvas: LiveViewCanvasSurface = { hidden: false };
      const peer = new FakeRtcPeer();
      peer.autoResolveLocal = false;
      peer.autoResolveRemote = false;
      peer.emitCandidateDuringSetLocal = "candidate:1 1 UDP 2130706431 127.0.0.1 50001 typ host";

      const channel = new LiveViewChannel({
        url: ws.url,
        session: "ses-queue",
        token: "tok-2",
        screen: { width: 1280, height: 720, devicePixelRatio: 1 },
      });
      let session: LiveViewWebRtcSession | null = null;

      channel.open();
      await ws.waitForReceived(1);

      session = new LiveViewWebRtcSession({
        video,
        canvas,
        sendSignal: (signal) => channel.sendSignal(signal),
        createPeer: () => peer,
      });
      session.start();

      // Wait a microtask tick for createOffer -> setLocalDescription (which fires early local candidate).
      await Promise.resolve();
      await Promise.resolve();
      // Nothing sent on the wire yet (only initial `open`), because offer hasn't been sent yet!
      expect(ws.received).toHaveLength(1);

      // Release setLocalDescription -> offer MUST precede the queued local candidate.
      peer.setLocalGate.resolve();
      await ws.waitForReceived(3);
      expect(ws.received[1]).toMatchObject({ kind: "signal", signal: { step: "offer" } });
      expect(ws.received[2]).toEqual({
        kind: "signal",
        signal: {
          step: "candidate",
          candidate: "candidate:1 1 UDP 2130706431 127.0.0.1 50001 typ host",
        },
      });

      // Remote answer + two trickled remote candidates arrive BEFORE setRemoteDescription resolves.
      session.handleSignal({ step: "answer", sdp: "v=0\r\nanswer" });
      session.handleSignal({
        step: "candidate",
        candidate: "candidate:2 1 UDP 2130706431 127.0.0.1 50002 typ host",
      });
      session.handleSignal({
        step: "candidate",
        candidate: "candidate:3 1 UDP 2130706431 127.0.0.1 50003 typ host",
      });

      expect(peer.closed).toBe(false);
      expect(peer.addedCandidates).toHaveLength(0);

      // Release setRemoteDescription -> queued remote candidates flush in order without InvalidStateError.
      peer.setRemoteGate.resolve();
      await new Promise<void>((resolve) => setTimeout(resolve, 10));

      expect(peer.closed).toBe(false);
      expect(peer.addedCandidates).toEqual([
        {
          candidate: "candidate:2 1 UDP 2130706431 127.0.0.1 50002 typ host",
          sdpMid: "0",
        },
        {
          candidate: "candidate:3 1 UDP 2130706431 127.0.0.1 50003 typ host",
          sdpMid: "0",
        },
      ]);

      session.close();
      channel.disconnect();
    },
  );

  test(
    "falls back to canvas on ICE failure and on post-active or post-answer fallback JPEG frames",
    { tags: ["story:12-39"] },
    async () => {
      const video = new FakeVideoSurface();
      const canvas: LiveViewCanvasSurface = { hidden: false };
      const signals: unknown[] = [];

      // Case 1: ICE fails after video became active via playing event.
      const peer1 = new FakeRtcPeer();
      const session1 = new LiveViewWebRtcSession({
        video,
        canvas,
        sendSignal: (signal) => signals.push(signal),
        createPeer: () => peer1,
      });
      session1.start();
      await Promise.resolve();
      peer1.emitTrack();
      session1.handleVideoPlaying();
      expect(session1.isActive).toBe(true);
      expect(video.hidden).toBe(false);
      expect(canvas.hidden).toBe(true);

      peer1.setIceConnectionState("failed");
      expect(peer1.closed).toBe(true);
      expect(session1.isActive).toBe(false);
      expect(session1.isOpen).toBe(false);
      expect(video.srcObject).toBeNull();
      expect(video.hidden).toBe(true);
      expect(canvas.hidden).toBe(false);

      // Case 2: Server falls back to JPEG after sending answer (e.g., server-side ICE timeout).
      const peer2 = new FakeRtcPeer();
      const session2 = new LiveViewWebRtcSession({
        video,
        canvas,
        sendSignal: (signal) => signals.push(signal),
        createPeer: () => peer2,
      });
      session2.start();
      await Promise.resolve();
      session2.handleSignal({ step: "answer", sdp: "v=0\r\nanswer" });
      session2.handleJpegFrame();
      expect(peer2.closed).toBe(true);
      expect(session2.isOpen).toBe(false);
      expect(video.hidden).toBe(true);
      expect(canvas.hidden).toBe(false);
    },
  );

  test(
    "updates frame dimensions on video loadedmetadata and resize events",
    { tags: ["story:12-39"] },
    async () => {
      const video = new FakeVideoSurface();
      const canvas: LiveViewCanvasSurface = { hidden: false };
      const peer = new FakeRtcPeer();
      const dimensions: Array<readonly [number, number]> = [];

      const session = new LiveViewWebRtcSession({
        video,
        canvas,
        sendSignal: () => {},
        onVideoDimensions: (width, height) => {
          dimensions.push([width, height]);
        },
        createPeer: () => peer,
      });

      session.start();
      await Promise.resolve();
      peer.emitTrack();

      video.videoWidth = 640;
      video.videoHeight = 480;
      video.dispatch("loadedmetadata");

      video.videoWidth = 1280;
      video.videoHeight = 720;
      video.dispatch("resize");

      video.dispatch("playing");
      expect(session.isActive).toBe(true);
      expect(dimensions).toEqual([
        [640, 480],
        [1280, 720],
        [1280, 720],
      ]);

      session.close();
      // After close, listeners are detached so stale video events do not mutate dimensions.
      video.videoWidth = 320;
      video.videoHeight = 240;
      video.dispatch("resize");
      expect(dimensions).toHaveLength(3);
    },
  );

  test(
    "closes peer cleanly on pre-answer engine fallback without answer while preserving pre-offer JPEG retention",
    { tags: ["story:12-39"] },
    async () => {
      const video = new FakeVideoSurface();
      const canvas: LiveViewCanvasSurface = { hidden: false };

      // Case 1: Pre-offer frames keep peer open, 1 in-flight post-offer frame
      // keeps peer open, and a 2nd post-offer frame without `answer` proves
      // pre-answer engine fallback and closes the peer.
      const peer1 = new FakeRtcPeer();
      peer1.autoResolveLocal = false;
      const session1 = new LiveViewWebRtcSession({
        video,
        canvas,
        sendSignal: () => {},
        createPeer: () => peer1,
      });
      session1.start();
      await Promise.resolve();

      session1.handleJpegFrame();
      session1.handleJpegFrame();
      expect(peer1.closed).toBe(false);
      expect(session1.isOpen).toBe(true);

      peer1.setLocalGate.resolve();
      await new Promise<void>((resolve) => setTimeout(resolve, 10));

      // Single in-flight JPEG frame right after offer keeps peer open.
      session1.handleJpegFrame();
      expect(peer1.closed).toBe(false);
      expect(session1.isOpen).toBe(true);

      // Second post-offer JPEG frame without any answer -> pre-answer fallback!
      session1.handleJpegFrame();
      expect(peer1.closed).toBe(true);
      expect(session1.isOpen).toBe(false);
      expect(video.hidden).toBe(true);
      expect(canvas.hidden).toBe(false);

      // Case 2: Static page where engine `resume_jpeg_fallback()` re-sends frame 1
      // right after offer without answering -> closes peer immediately.
      const peer2 = new FakeRtcPeer();
      peer2.autoResolveLocal = false;
      const session2 = new LiveViewWebRtcSession({
        video,
        canvas,
        sendSignal: () => {},
        createPeer: () => peer2,
      });
      session2.start();
      await Promise.resolve();
      session2.handleJpegFrame({ frame: 1, width: 800, height: 600 });
      expect(peer2.closed).toBe(false);

      peer2.setLocalGate.resolve();
      await new Promise<void>((resolve) => setTimeout(resolve, 10));
      session2.handleJpegFrame({ frame: 1, width: 800, height: 600 });
      expect(peer2.closed).toBe(true);
      expect(session2.isOpen).toBe(false);

      // Case 3: Silent no-WebRTC engine sends neither `answer` nor further JPEG
      // frames -> answer timeout closes `#peer` cleanly.
      const peer3 = new FakeRtcPeer();
      const session3 = new LiveViewWebRtcSession({
        video,
        canvas,
        sendSignal: () => {},
        createPeer: () => peer3,
        answerTimeoutMs: 30,
      });
      session3.start();
      await new Promise<void>((resolve) => setTimeout(resolve, 80));
      expect(peer3.closed).toBe(true);
      expect(session3.isOpen).toBe(false);
      expect(video.hidden).toBe(true);
      expect(canvas.hidden).toBe(false);

      // Case 4: Receiving `answer` before answer timeout clears the timer so a
      // healthy negotiating peer is not closed prematurely.
      const peer4 = new FakeRtcPeer();
      const session4 = new LiveViewWebRtcSession({
        video,
        canvas,
        sendSignal: () => {},
        createPeer: () => peer4,
        answerTimeoutMs: 30,
      });
      session4.start();
      await Promise.resolve();
      await Promise.resolve();
      session4.handleSignal({ step: "answer", sdp: "v=0\r\nanswer" });
      await new Promise<void>((resolve) => setTimeout(resolve, 60));
      expect(peer4.closed).toBe(false);
      expect(session4.isOpen).toBe(true);
      session4.close();
    },
  );

  test(
    "preserves 1280x720 CSS viewport mapping when video is downscaled to 640x360 or HiDPI 2560x1440 and uses video dims only as fallback",
    { tags: ["story:12-39"] },
    async () => {
      const ws = await startWsHarness();
      const video = new FakeVideoSurface();
      const canvas: LiveViewCanvasSurface = { hidden: false };
      const peer = new FakeRtcPeer();

      let frameWidth = 1280;
      let frameHeight = 720;
      let hasViewportDimensions = false;
      const videoDimCallbacks: Array<readonly [number, number]> = [];
      let session: LiveViewWebRtcSession | null = null;
      const getSession = (): LiveViewWebRtcSession | null => session;

      const channel = new LiveViewChannel({
        url: ws.url,
        session: "ses-vp-scale",
        token: "tok-vp-scale",
        screen: { width: 640, height: 360, devicePixelRatio: 1 },
        onConnection: (detail) => {
          if (detail.status === "connected") {
            session = new LiveViewWebRtcSession({
              video,
              canvas,
              sendSignal: (signal) => channel.sendSignal(signal),
              onVideoDimensions: (width, height) => {
                videoDimCallbacks.push([width, height]);
                if (!hasViewportDimensions) {
                  frameWidth = width;
                  frameHeight = height;
                }
              },
              createPeer: () => peer,
            });
            session.start();
          }
        },
        onSignal: (signal) => getSession()?.handleSignal(signal),
        onSession: (detail) => {
          if (detail.kind === "frame") {
            if (detail.width > 0 && detail.height > 0) {
              frameWidth = detail.width;
              frameHeight = detail.height;
              hasViewportDimensions = true;
            }
            getSession()?.handleJpegFrame({
              frame: detail.frame,
              width: detail.width,
              height: detail.height,
            });
            channel.acknowledge(detail.frame);
          }
        },
      });

      channel.open();
      await ws.waitForReceived(1);
      ws.send({ kind: "opened", session: "ses-vp-scale", tier: "screencast" });

      // Pre-offer JPEG frame establishes authoritative 1280x720 CSS viewport.
      ws.send({
        kind: "frame",
        frame: 1,
        page: "p1",
        width: 1280,
        height: 720,
        data: "ZmFrZQ==",
      });
      await ws.waitForReceived(3); // open + offer + ack(1)

      ws.send({ kind: "signal", signal: { step: "answer", sdp: "v=0\r\nanswer" } });
      await new Promise<void>((resolve) => setTimeout(resolve, 10));
      peer.emitTrack();
      peer.setIceConnectionState("connected");

      // Downscaled 640x360 <video> fires loadedmetadata/resize/playing.
      video.videoWidth = 640;
      video.videoHeight = 360;
      video.dispatch("loadedmetadata");
      video.dispatch("resize");
      video.dispatch("playing");

      const videoRect = { left: 0, top: 0, width: 640, height: 360 };
      expect(videoDimCallbacks).toEqual([]);
      expect(frameWidth).toBe(1280);
      expect(frameHeight).toBe(720);
      expect(mapClientPoint(320, 180, videoRect, frameWidth, frameHeight)).toEqual({
        x: 640,
        y: 360,
      });

      // HiDPI 2560x1440 video resize also must not overwrite CSS viewport dims.
      video.videoWidth = 2560;
      video.videoHeight = 1440;
      video.dispatch("resize");
      expect(videoDimCallbacks).toEqual([]);
      expect(mapClientPoint(320, 180, videoRect, frameWidth, frameHeight)).toEqual({
        x: 640,
        y: 360,
      });

      // Wire frame with resized remote CSS viewport (1000x500) updates mapping.
      ws.send({
        kind: "frame",
        frame: 2,
        page: "p1",
        width: 1000,
        height: 500,
        data: "ZmFrZQ==",
      });
      await ws.waitForReceived(4);
      expect(frameWidth).toBe(1000);
      expect(frameHeight).toBe(500);
      expect(mapClientPoint(320, 180, videoRect, frameWidth, frameHeight)).toEqual({
        x: 500,
        y: 250,
      });

      getSession()?.close();
      channel.disconnect();

      // Fallback case: when NO wire CSS viewport frame was received, video dims
      // are emitted as fallback and map the 640x360 center to (320, 180).
      const fallbackVideo = new FakeVideoSurface();
      const fallbackCanvas: LiveViewCanvasSurface = { hidden: false };
      const fallbackPeer = new FakeRtcPeer();
      let fallbackW = 1280;
      let fallbackH = 720;
      const fallbackSession = new LiveViewWebRtcSession({
        video: fallbackVideo,
        canvas: fallbackCanvas,
        sendSignal: () => {},
        onVideoDimensions: (width, height) => {
          fallbackW = width;
          fallbackH = height;
        },
        createPeer: () => fallbackPeer,
      });
      fallbackSession.start();
      await Promise.resolve();
      fallbackPeer.emitTrack();
      fallbackVideo.videoWidth = 640;
      fallbackVideo.videoHeight = 360;
      fallbackVideo.dispatch("loadedmetadata");
      expect(mapClientPoint(320, 180, videoRect, fallbackW, fallbackH)).toEqual({
        x: 320,
        y: 180,
      });
      fallbackSession.close();
    },
  );
});
